//! Tab through a kit virtual list, drawn or not.
//!
//! A GPUI list paints only the items in its viewport, and only painted
//! elements are in the window's Tab order. Left to the toolkit, Tab skipped
//! every control in an item below or above the viewport (Actions rows past
//! the first screen, the stacked meeting's About card under a long
//! transcript), and a popover hosted by a row disappeared from the Tab order
//! as soon as Tab moved past its row and the list scrolled the row away.
//!
//! Every kit virtual list therefore moves Tab and Shift+Tab itself while
//! focus is inside it (the `KitList` key context):
//!
//! - within an item, Tab moves as the toolkit does;
//! - from an item's last stop, Tab enters the popover that item hosts, if
//!   one is open, then the next item that holds a stop; Shift+Tab mirrors it;
//! - an item that is not drawn but that the view says holds stops
//!   ([`super::VirtualList::tab_items`]) is scrolled into view first and
//!   entered on the next frame;
//! - past the list's last stop, Tab leaves the list as the toolkit does
//!   (keeping any modal focus trap); when the list is all the window holds,
//!   it wraps to the list's first stop.
//!
//! Tab from outside the list enters it as a document would: at its first
//! stop in list order (Shift+Tab: its last), wherever the list stands. The
//! toolkit knows only what is drawn, so it lands on the first stop in view;
//! when an item before it holds a stop (a named item scrolled out of view,
//! the stacked meeting's header above its transcript), the list brings that
//! item into view and enters it. Left to the toolkit, a cycle that leaves
//! the list (for the toolbar) and comes back skipped everything above the
//! viewport for good, an open popover hosted there included.
//!
//! When no drawn item is one the view names, the toolkit would pass the list
//! by: a list whose one stop is its selected row, after the person scrolled
//! that row away. Then two zero-size gates, one before the items and one
//! after, are Tab stops. Tab from before the list lands on the first and
//! enters the first named item; Shift+Tab from after the list lands on the
//! second and enters the last named item. The item is scrolled into view
//! first, as within the list. Traversal inside the list never stops on a
//! gate.
//!
//! Popovers are drawn after everything else, so the toolkit's Tab from
//! outside reaches a popover an item hosts last (Shift+Tab: first). Such a
//! Tab goes on past the list's popovers the way it was going, and Shift+Tab
//! from after the list that lands on the last item enters its popover
//! first: a popover is only ever right after its item.
//!
//! An item that holds focus stays in the frame: when the wheel moves the list
//! away from it, the list draws it out of sight (as GPUI does for items whose
//! focus handles a view registers), so focus and the keyboard stay with it;
//! when a layout change pushes it out of view, the list shows it again.
//!
//! Each drawn item carries two zero-size focusable markers that are not Tab
//! stops, one before its content and one after, and a container handle on
//! its own dispatch node; so does every popover's content ([`layer`]). They
//! let the traversal find an item's or a popover's first and last stop, and
//! which item a drawn popover belongs to.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;

use gpui::{
    AnyElement, App, AvailableSpace, Bounds, DispatchPhase, Element, ElementId, FocusHandle,
    GlobalElementId, InspectorElementId, InteractiveElement as _, IntoElement, LayoutId, ListState,
    Pixels, SharedString, WeakFocusHandle, Window, div, size,
};

gpui::actions!(
    kit_list,
    [
        /// Tab inside a kit virtual list.
        NextInList,
        /// Shift+Tab inside a kit virtual list.
        PreviousInList
    ]
);

/// The key context every kit virtual list sets.
pub(crate) const CONTEXT: &str = "KitList";

/// Bind Tab and Shift+Tab in kit virtual lists. A deeper context than the
/// toolkit root's, so it wins while focus is inside a list. Also note where
/// every Tab and Shift+Tab took focus, so a list can tell the toolkit's Tab
/// from outside reaching a popover it hosts.
pub(crate) fn bind_keys(cx: &mut App) {
    cx.bind_keys([
        gpui::KeyBinding::new("tab", NextInList, Some(CONTEXT)),
        gpui::KeyBinding::new("shift-tab", PreviousInList, Some(CONTEXT)),
    ]);
    cx.observe_keystrokes(|event, window, cx| {
        let keys = &event.keystroke;
        let tab = keys.key == "tab"
            && !(keys.modifiers.control || keys.modifiers.alt || keys.modifiers.platform);
        let landing = window
            .focused(cx)
            .filter(|_| tab)
            .map(|focus| (!keys.modifiers.shift, focus.downgrade()));
        LAST_TAB.set(landing);
    })
    .detach();
}

thread_local! {
    /// Which way the last key press was Tab, and where it took focus.
    static LAST_TAB: RefCell<Option<(bool, WeakFocusHandle)>> = const { RefCell::new(None) };
}

/// Whether `focus` is where the last key, a Tab (`Some(true)`) or Shift+Tab
/// (`Some(false)`), took it.
fn tab_landed_on(focus: &FocusHandle) -> Option<bool> {
    LAST_TAB.with_borrow(|last| {
        last.as_ref()
            .filter(|(_, landing)| landing.upgrade().as_ref() == Some(focus))
            .map(|(forward, _)| *forward)
    })
}

/// Which items hold Tab stops, for items that are not drawn.
pub(crate) type TabItems = Rc<dyn Fn(usize) -> bool>;

/// Draws item `ix` of a kit list, wrapped as the list draws it.
pub(crate) type BuildItem = Rc<dyn Fn(usize, &mut Window, &mut App) -> AnyElement>;

/// The focus handles one item (or popover layer) keeps across frames.
#[derive(Clone)]
struct ItemHandles {
    /// On the item's own dispatch node: tells whether focus is inside.
    container: FocusHandle,
    /// Not Tab stops: mark where the item's stops begin and end.
    start: FocusHandle,
    end: FocusHandle,
}

/// A popover's content as drawn in the last frame.
#[derive(Clone)]
struct Hosted(ItemHandles);

impl Hosted {
    fn contains(&self, focus: &FocusHandle, window: &Window) -> bool {
        self.0.container.contains(focus, window)
    }
}

thread_local! {
    /// Popover layers drawn so far, held weakly: a layer that is no longer
    /// drawn drops its handles with its element state.
    static LAYERS: RefCell<Vec<[WeakFocusHandle; 3]>> = const { RefCell::new(Vec::new()) };
}

fn drawn_layers() -> Vec<Hosted> {
    LAYERS.with_borrow_mut(|layers| {
        let mut live = Vec::new();
        layers.retain(|[container, start, end]| {
            match (container.upgrade(), start.upgrade(), end.upgrade()) {
                (Some(container), Some(start), Some(end)) => {
                    live.push(Hosted(ItemHandles {
                        container,
                        start,
                        end,
                    }));
                    true
                }
                _ => false,
            }
        });
        live
    })
}

#[derive(Clone, Copy)]
enum Side {
    Start,
    End,
}

/// An item Tab scrolled into view, to enter once it is drawn.
#[derive(Clone, Copy)]
struct Pending {
    ix: usize,
    side: Side,
    /// Frames waited for the list to draw it.
    waited: u8,
    /// Whether it was drawn in the last frame: it is entered on its second
    /// drawn frame, once a popover it hosts (whose toolkit state comes back
    /// with the item) is drawn as well.
    drawn: bool,
}

/// Where Tab from outside enters a list none of whose drawn items holds a
/// named stop (see the module docs): `head` before the items, `tail` after.
#[derive(Clone)]
struct Gates {
    head: FocusHandle,
    tail: FocusHandle,
}

/// One list's traversal state, kept in the list's element state.
#[derive(Default)]
pub(crate) struct ListTab {
    items: RefCell<HashMap<usize, ItemHandles>>,
    gates: RefCell<Option<Gates>>,
    /// Items painted in the last frame, in paint order.
    painted: RefCell<Vec<usize>>,
    /// An item scrolled into view to be entered once it is drawn.
    pending: Cell<Option<Pending>>,
    /// Where focus was when that entry was scheduled (the item Tab left, or
    /// a gate): the entry is for that Tab only. If anything else takes focus
    /// meanwhile (a newer request, a dialog), the entry is dropped.
    pending_from: RefCell<Option<WeakFocusHandle>>,
    /// Where the list stood when its last frame was painted.
    settled: Cell<Option<gpui::ListOffset>>,
    /// Whether focus was in the list (an item, a popover an item hosts, a
    /// gate) when its last frame was painted.
    held_focus: Cell<bool>,
    /// That item, kept in the frame out of sight since the list moved away
    /// from it.
    away: Cell<Option<usize>>,
    /// Where the list stood when its last frame was painted, whoever moved
    /// it (a reveal too).
    painted_top: Cell<Option<gpui::ListOffset>>,
    /// Items that hosted an open popover when last drawn. While such an
    /// item is out of view, the list still lays it out (without drawing
    /// it), so the popover's state, kept by its element, lives on: a
    /// toolkit popover held open re-opened as its item came back into view
    /// and took focus for its surface, wherever focus was.
    hosting: RefCell<std::collections::BTreeSet<usize>>,
    /// The person moved the list (the wheel) since focus was last in it:
    /// Tab from outside then enters where they left it, at the first stop
    /// in view, instead of at the list's first stop.
    wheeled: Cell<bool>,
}

thread_local! {
    /// Whether the list being prepainted was moved since its last frame by
    /// someone other than a reveal: its view (restoring a place, following
    /// playback, jumping to a match) or the person (the wheel).
    static OWNER_MOVED: Cell<bool> = const { Cell::new(false) };
}

/// One owner of a list's position per frame: in a frame where the view
/// placed the list ([`super::VirtualList::placed_by_view`]) or the list
/// moved since its last frame without a reveal (the person's wheel), a newly
/// focused item does not move it again; the reveal records the focus and
/// leaves the position alone.
pub(crate) fn owner_moved() -> bool {
    OWNER_MOVED.get()
}

impl ListTab {
    /// A reveal moved the list: that is not its view's or the person's move.
    pub(crate) fn revealed(&self, list: &ListState) {
        if self.settled.get().is_some() {
            self.settled.set(Some(list.logical_scroll_top()));
        }
    }

    fn handles(&self, ix: usize, cx: &mut App) -> ItemHandles {
        self.items
            .borrow_mut()
            .entry(ix)
            .or_insert_with(|| ItemHandles {
                container: cx.focus_handle(),
                start: cx.focus_handle(),
                end: cx.focus_handle(),
            })
            .clone()
    }

    fn handles_of(&self, ix: usize) -> Option<ItemHandles> {
        self.items.borrow().get(&ix).cloned()
    }

    fn gates(&self, cx: &mut App) -> Gates {
        self.gates
            .borrow_mut()
            .get_or_insert_with(|| Gates {
                head: cx.focus_handle(),
                tail: cx.focus_handle(),
            })
            .clone()
    }

    /// The side Tab entered the list from, when a gate holds focus.
    fn entered_by_gate(&self, focus: Option<&FocusHandle>) -> Option<Side> {
        let gates = self.gates.borrow();
        let (gates, focus) = (gates.as_ref()?, focus?);
        if *focus == gates.head {
            Some(Side::Start)
        } else if *focus == gates.tail {
            Some(Side::End)
        } else {
            None
        }
    }

    fn is_gate(&self, focus: &FocusHandle) -> bool {
        self.entered_by_gate(Some(focus)).is_some()
    }

    fn holds(&self, focus: &FocusHandle, window: &Window) -> bool {
        self.item_of(focus, window).is_some()
            || self.in_any_popover(focus, window)
            || self.is_gate(focus)
    }

    fn is_drawn(&self, ix: usize) -> bool {
        self.painted.borrow().contains(&ix)
    }

    /// The drawn item whose content (or hosted popover) holds `focus`.
    fn item_of(&self, focus: &FocusHandle, window: &Window) -> Option<usize> {
        let items = self.items.borrow();
        self.painted.borrow().iter().copied().find(|ix| {
            items
                .get(ix)
                .is_some_and(|item| item.container.contains(focus, window))
        })
    }

    /// The popover drawn in the last frame whose opener is in item `ix`
    /// (its layer hangs from the item in the dispatch tree).
    fn open_popover(&self, ix: usize, window: &Window) -> Option<Hosted> {
        let item = self.handles_of(ix)?;
        drawn_layers()
            .into_iter()
            .find(|layer| item.container.contains(&layer.0.container, window))
    }

    fn in_any_popover(&self, focus: &FocusHandle, window: &Window) -> bool {
        let painted = self.painted.borrow().clone();
        painted
            .into_iter()
            .filter_map(|ix| self.open_popover(ix, window))
            .any(|popover| popover.contains(focus, window))
    }

    /// The first (or last) Tab stop of drawn item `ix`'s own content.
    fn edge_of_item(
        &self,
        ix: usize,
        side: Side,
        window: &mut Window,
        cx: &mut App,
    ) -> Option<FocusHandle> {
        let item = self.handles_of(ix)?;
        let stop = match side {
            Side::Start => probe(&item.start, true, window, cx),
            Side::End => probe(&item.end, false, window, cx),
        }?;
        let own = item.container.contains(&stop, window)
            && !self
                .open_popover(ix, window)
                .is_some_and(|popover| popover.contains(&stop, window));
        own.then_some(stop)
    }
}

/// The stop Tab (or Shift+Tab) reaches from `from`, which may be a marker.
/// Moves focus; callers set the final focus themselves.
fn probe(
    from: &FocusHandle,
    forward: bool,
    window: &mut Window,
    cx: &mut App,
) -> Option<FocusHandle> {
    window.focus(from, cx);
    if forward {
        window.focus_next(cx);
    } else {
        window.focus_prev(cx);
    }
    window.focused(cx).filter(|stop| stop != from)
}

fn popover_edge(
    popover: &Hosted,
    side: Side,
    window: &mut Window,
    cx: &mut App,
) -> Option<FocusHandle> {
    // The content's own stops only: a toolkit popover's surface (its
    // dialog, a tab group) holds the content and is not one of them.
    let content = |stop: &FocusHandle, window: &Window| popover.contains(stop, window);
    match side {
        Side::Start => {
            probe(&popover.0.start, true, window, cx).filter(|stop| content(stop, window))
        }
        // Stepping back from the end marker can land on a toolkit popover's
        // surface (its tab group) rather than its last member: then step
        // forward through the content and keep the last stop inside it.
        Side::End => probe(&popover.0.end, false, window, cx)
            .filter(|stop| content(stop, window))
            .or_else(|| {
                let mut seen: Vec<FocusHandle> = Vec::new();
                let mut from = popover.0.start.clone();
                for _ in 0..64 {
                    match probe(&from, true, window, cx).filter(|stop| content(stop, window)) {
                        Some(stop) if !seen.contains(&stop) => {
                            from = stop.clone();
                            seen.push(stop);
                        }
                        _ => break,
                    }
                }
                seen.pop()
            }),
    }
}

/// The toolkit root's traversal: one step, kept inside an active modal
/// focus trap.
fn advance(forward: bool, window: &mut Window, cx: &mut App) {
    let trap = gpui::base::active_focus_trap(window, cx);
    let step = |window: &mut Window, cx: &mut App| {
        if forward {
            window.focus_next(cx);
        } else {
            window.focus_prev(cx);
        }
    };
    step(window, cx);
    if let Some(trap) = trap {
        let mut visited = Vec::new();
        while !trap.contains_focused(window, cx) {
            let focused = window.focused(cx);
            if visited.contains(&focused) {
                trap.focus(window, cx);
                break;
            }
            visited.push(focused);
            step(window, cx);
        }
    }
}

/// What a list needs to move Tab through its items.
#[derive(Clone)]
pub(crate) struct Traversal {
    pub(crate) tab: Rc<ListTab>,
    pub(crate) list: ListState,
    pub(crate) items: Option<TabItems>,
}

impl Traversal {
    fn holds_stops(&self, ix: usize) -> bool {
        self.items.as_ref().is_some_and(|items| items(ix))
    }

    /// Handle Tab (or Shift+Tab); `false` lets the toolkit root handle it.
    fn step(&self, forward: bool, window: &mut Window, cx: &mut App) -> bool {
        let Some(focus) = window.focused(cx) else {
            return false;
        };
        let Some(ix) = self.tab.item_of(&focus, window) else {
            return false;
        };
        // A dialog anchored to this item owns its own focus order.
        // A list inside a dialog still uses its ordinary item traversal.
        if gpui::base::active_focus_trap(window, cx)
            .is_some_and(|trap| self.tab.item_of(&trap, window) == Some(ix))
        {
            advance(forward, window, cx);
            return true;
        }
        let popover = self.tab.open_popover(ix, window);
        let side = if forward { Side::End } else { Side::Start };
        if let Some(popover) = popover
            .as_ref()
            .filter(|popover| popover.contains(&focus, window))
        {
            let edge = popover_edge(popover, side, window, cx);
            window.focus(&focus, cx);
            if edge.as_ref() != Some(&focus) {
                advance(forward, window, cx);
                return true;
            }
            if forward {
                self.after(ix, &focus, window, cx);
            } else {
                // Back from the popover to the item that opened it.
                match self.tab.edge_of_item(ix, Side::End, window, cx) {
                    Some(stop) => window.focus(&stop, cx),
                    None => self.before(ix, &focus, window, cx),
                }
            }
            return true;
        }
        let edge = self.tab.edge_of_item(ix, side, window, cx);
        window.focus(&focus, cx);
        if edge.as_ref() != Some(&focus) {
            advance(forward, window, cx);
            return true;
        }
        if forward {
            if let Some(stop) = popover
                .as_ref()
                .and_then(|popover| popover_edge(popover, Side::Start, window, cx))
            {
                window.focus(&stop, cx);
            } else {
                window.focus(&focus, cx);
                self.after(ix, &focus, window, cx);
            }
        } else {
            self.before(ix, &focus, window, cx);
        }
        true
    }

    /// Enter drawn item `ix` from `side`: its own stops, then (forward) or
    /// first (backward) the popover it hosts.
    fn enter(
        &self,
        ix: usize,
        side: Side,
        window: &mut Window,
        cx: &mut App,
    ) -> Option<FocusHandle> {
        let popover = self.tab.open_popover(ix, window);
        match side {
            Side::Start => self
                .tab
                .edge_of_item(ix, Side::Start, window, cx)
                .or_else(|| popover_edge(popover.as_ref()?, Side::Start, window, cx)),
            Side::End => popover
                .as_ref()
                .and_then(|popover| popover_edge(popover, Side::End, window, cx))
                .or_else(|| self.tab.edge_of_item(ix, Side::End, window, cx)),
        }
    }

    /// Move to the next item after `ix` that holds a stop.
    fn after(&self, ix: usize, from: &FocusHandle, window: &mut Window, cx: &mut App) {
        for next in ix + 1..self.list.item_count() {
            if self.seek(next, Side::Start, from, window, cx) {
                return;
            }
        }
        self.leave(true, from, window, cx);
    }

    /// Move to the previous item before `ix` that holds a stop.
    fn before(&self, ix: usize, from: &FocusHandle, window: &mut Window, cx: &mut App) {
        for previous in (0..ix).rev() {
            if self.seek(previous, Side::End, from, window, cx) {
                return;
            }
        }
        self.leave(false, from, window, cx);
    }

    /// Scroll item `ix` into view, to enter it from `side` once it is drawn.
    fn bring(&self, ix: usize, side: Side, from: Option<&FocusHandle>) {
        self.tab
            .pending_from
            .replace(from.map(FocusHandle::downgrade));
        self.tab.pending.set(Some(Pending {
            ix,
            side,
            waited: 0,
            drawn: false,
        }));
        if self.list.item_is_above_viewport(ix).is_none()
            || self.list.item_is_below_viewport(ix).is_none()
        {
            // Not measured yet: GPUI's reveal counts such rows as
            // empty; put it at the top.
            self.list.scroll_to(gpui::ListOffset {
                item_ix: ix,
                offset_in_item: Pixels::ZERO,
            });
        } else {
            self.list.scroll_to_reveal_item(ix);
        }
        self.tab.revealed(&self.list);
    }

    /// The named item Tab from outside enters through a gate. As in a
    /// document, from before the list its first, from after it its last;
    /// but where the person wheeled the list since focus was last in it,
    /// the one nearest what they are looking at: from before, the first at
    /// or after the viewport (else the last before it); from after, the last
    /// at or before the viewport's end (else the first after it).
    fn entry(&self, side: Side) -> Option<usize> {
        let items = self.items.as_ref()?;
        let count = self.list.item_count();
        if !self.tab.wheeled.get() {
            return match side {
                Side::Start => (0..count).find(|ix| items(*ix)),
                Side::End => (0..count).rev().find(|ix| items(*ix)),
            };
        }
        let top = self.list.logical_scroll_top().item_ix.min(count);
        match side {
            Side::Start => (top..count)
                .find(|ix| items(*ix))
                .or_else(|| (0..top).rev().find(|ix| items(*ix))),
            Side::End => {
                let end = self
                    .tab
                    .painted
                    .borrow()
                    .iter()
                    .copied()
                    .max()
                    .unwrap_or(top)
                    .min(count.saturating_sub(1));
                (0..=end)
                    .rev()
                    .find(|ix| items(*ix))
                    .or_else(|| (end + 1..count).find(|ix| items(*ix)))
            }
        }
    }

    /// The toolkit's Tab (`forward`) or Shift+Tab from outside the list
    /// landed in it. The toolkit knows only what is drawn: it lands on the
    /// first stop in view (backwards, the last), or on a popover an item
    /// hosts, since popovers are drawn after everything else. Enter the
    /// list where a document would instead: at its first stop in list order
    /// (backwards, its last); only where the person wheeled the list since
    /// focus was last in it, at the stop in view the toolkit found. A
    /// popover is right after its item: Tab passes this list's popovers on
    /// the way in, and Shift+Tab enters the last item's popover first.
    fn enter_from_outside(&self, forward: bool, wheeled: bool, window: &mut Window, cx: &mut App) {
        for _ in 0..64 {
            match window.focused(cx) {
                Some(stop) if self.tab.in_any_popover(&stop, window) => {
                    advance(forward, window, cx);
                }
                _ => break,
            }
        }
        let Some(stop) = window.focused(cx) else {
            return;
        };
        let Some(ix) = self.tab.item_of(&stop, window) else {
            return;
        };
        let count = self.list.item_count();
        let (side, earlier): (Side, Box<dyn Iterator<Item = usize>>) = if wheeled {
            // Where the person left the list: the stop in view.
            (Side::Start, Box::new(std::iter::empty()))
        } else if forward {
            (Side::Start, Box::new(0..ix))
        } else {
            (Side::End, Box::new((ix + 1..count).rev()))
        };
        for other in earlier {
            if self.tab.is_drawn(other) {
                if let Some(first) = self.enter(other, side, window, cx) {
                    window.focus(&first, cx);
                    return;
                }
                window.focus(&stop, cx);
            } else if self.holds_stops(other) {
                // Not drawn: enter it through the gate on this side, as Tab
                // from outside a list with no named item drawn does. The
                // stop the toolkit landed on would ask to be revealed on
                // the next frame and scroll the list straight back; the
                // gate is a zero-size marker that asks for nothing.
                let gates = self.tab.gates(cx);
                window.focus(if forward { &gates.head } else { &gates.tail }, cx);
                window.refresh();
                return;
            }
        }
        if forward {
            window.focus(&stop, cx);
            return;
        }
        // Nothing comes after item `ix`: a popover it hosts is the last stop.
        match self
            .tab
            .open_popover(ix, window)
            .and_then(|popover| popover_edge(&popover, Side::End, window, cx))
        {
            Some(last) => window.focus(&last, cx),
            None => window.focus(&stop, cx),
        }
    }

    /// Whether the gates are Tab stops this frame: the view names items, and
    /// none of the drawn ones.
    fn gates_open(&self) -> bool {
        let Some(items) = self.items.as_ref() else {
            return false;
        };
        !self.tab.painted.borrow().iter().any(|ix| items(*ix))
            && (0..self.list.item_count()).any(|ix| items(ix))
    }

    /// Try item `ix`: enter it if it is drawn and holds a stop; scroll it
    /// into view if it is not drawn but holds stops. `true` when done.
    fn seek(
        &self,
        ix: usize,
        side: Side,
        from: &FocusHandle,
        window: &mut Window,
        cx: &mut App,
    ) -> bool {
        if self.tab.is_drawn(ix) {
            if let Some(stop) = self.enter(ix, side, window, cx) {
                window.focus(&stop, cx);
                return true;
            }
            window.focus(from, cx);
            return false;
        }
        if self.holds_stops(ix) {
            self.bring(ix, side, Some(from));
            window.focus(from, cx);
            window.refresh();
            return true;
        }
        false
    }

    /// Leave the list past its last (or before its first) stop.
    fn leave(&self, forward: bool, from: &FocusHandle, window: &mut Window, cx: &mut App) {
        let edge = {
            let painted = self.tab.painted.borrow();
            let ix = if forward {
                painted.last()
            } else {
                painted.first()
            };
            ix.and_then(|ix| self.tab.handles_of(*ix))
                .map(|item| if forward { item.end } else { item.start })
        };
        let Some(edge) = edge else {
            window.focus(from, cx);
            advance(forward, window, cx);
            return;
        };
        window.focus(&edge, cx);
        advance(forward, window, cx);
        // Popovers are painted after everything else; they were passed
        // with their items. The list's own gates are for Tab from outside.
        for _ in 0..64 {
            match window.focused(cx) {
                Some(stop) if self.tab.in_any_popover(&stop, window) || self.tab.is_gate(&stop) => {
                    advance(forward, window, cx);
                }
                _ => break,
            }
        }
        let landed = window.focused(cx);
        let wrapped = landed
            .as_ref()
            .is_some_and(|stop| stop == &edge || self.tab.item_of(stop, window).is_some());
        if !wrapped {
            return;
        }
        // The list is all the window holds: wrap to its first (last) stop.
        let count = self.list.item_count();
        let order: Box<dyn Iterator<Item = usize>> = if forward {
            Box::new(0..count)
        } else {
            Box::new((0..count).rev())
        };
        let side = if forward { Side::Start } else { Side::End };
        for ix in order {
            if self.seek(ix, side, from, window, cx) {
                return;
            }
        }
        window.focus(from, cx);
    }

    /// After a frame: enter an item that was scrolled into view for Tab.
    fn resolve_pending(&self, window: &mut Window, cx: &mut App) {
        let Some(pending) = self.tab.pending.get() else {
            return;
        };
        // Focus moved out of the list since the entry was scheduled (a
        // newer request, a dialog): it is not this Tab's to finish any more.
        // (A toolkit popover the item hosts may take focus for its surface
        // as the item comes back into view; that is still this list.)
        let from = self
            .tab
            .pending_from
            .borrow()
            .as_ref()
            .and_then(WeakFocusHandle::upgrade);
        let focused = window.focused(cx);
        if focused != from && !focused.is_some_and(|focus| self.tab.holds(&focus, window)) {
            self.tab.pending.set(None);
            return;
        }
        let Pending {
            ix,
            side,
            waited,
            drawn,
        } = pending;
        if !self.tab.is_drawn(ix) || !drawn {
            // Not drawn yet, or drawn for the first time. If the list does
            // not draw it (it emptied, or the view moved it), give up after
            // a few frames and leave focus where it is.
            let next = (waited < 4).then_some(Pending {
                waited: waited + 1,
                drawn: self.tab.is_drawn(ix),
                ..pending
            });
            self.tab.pending.set(next);
            if next.is_some() {
                #[cfg(test)]
                super::focus_scroll::trace::mark_pending();
                window.refresh();
            }
            return;
        }
        self.tab.pending.set(None);
        let this = self.clone();
        window.defer(cx, move |window, cx| {
            let Some(focused) = window.focused(cx) else {
                return;
            };
            if Some(&focused) != from.as_ref() && !this.tab.holds(&focused, window) {
                return;
            }
            let from = focused;
            match this.enter(ix, side, window, cx) {
                Some(stop) => window.focus(&stop, cx),
                None => {
                    window.focus(&from, cx);
                    match side {
                        Side::Start => this.after(ix, &from, window, cx),
                        Side::End => this.before(ix, &from, window, cx),
                    }
                }
            }
        });
    }
}

/// One list item, or one popover's content: a container handle on its
/// dispatch node and the markers around its content.
pub(crate) struct ListItem {
    owner: Owner,
    handles: Option<ItemHandles>,
    child: AnyElement,
    markers: Option<(AnyElement, AnyElement)>,
    /// A toolkit popover's accessible name, and the element that gives it.
    name: Option<SharedString>,
    namer: Option<AnyElement>,
}

enum Owner {
    Item(Rc<ListTab>, usize),
    Layer(ElementId),
}

impl ListItem {
    pub(crate) fn new(tab: Rc<ListTab>, ix: usize, child: AnyElement, cx: &mut App) -> Self {
        let handles = tab.handles(ix, cx);
        Self {
            owner: Owner::Item(tab, ix),
            handles: Some(handles),
            child,
            markers: None,
            name: None,
            namer: None,
        }
    }
}

/// Wrap a popover's content (a kit popover's panel does it itself): when
/// the popover is drawn by an item of a kit virtual list, that list's Tab
/// order passes through it right after the item, even after Tab moved on
/// and the list scrolled the item away. Every toolkit popover's content
/// goes through here (a source check holds it).
pub(crate) fn layer(id: impl Into<ElementId>, content: impl IntoElement) -> ListItem {
    ListItem {
        owner: Owner::Layer(id.into()),
        handles: None,
        child: content.into_any_element(),
        markers: None,
        name: None,
        namer: None,
    }
}

/// [`layer`] for a toolkit popover, whose dialog has no accessible name of
/// its own (the toolkit gives none and takes none): `name` names it.
pub(crate) fn named_layer(
    id: impl Into<ElementId>,
    name: impl Into<SharedString>,
    content: impl IntoElement,
) -> ListItem {
    ListItem {
        name: Some(name.into()),
        ..layer(id, content)
    }
}

/// Names the nearest enclosing node with `role` from inside it: a toolkit
/// composite the app cannot name, such as a toolkit popover's dialog or a
/// combo box whose trigger content the app supplies. Its own node is a
/// generic container, which AccessKit's platform adapters leave out, so
/// assistive technology meets only the named host. A host the toolkit did
/// name keeps its name.
pub(crate) fn name_enclosing(role: gpui::Role, name: impl Into<SharedString>) -> impl IntoElement {
    NameHost {
        role,
        name: name.into(),
    }
}

struct NameHost {
    role: gpui::Role,
    name: SharedString,
}

impl IntoElement for NameHost {
    type Element = Self;

    fn into_element(self) -> Self {
        self
    }
}

impl Element for NameHost {
    type RequestLayoutState = ();
    type PrepaintState = ();

    fn id(&self) -> Option<ElementId> {
        Some("kit-name-host".into())
    }

    fn source_location(&self) -> Option<&'static std::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, ()) {
        (window.request_layout(gpui::Style::default(), [], cx), ())
    }

    fn prepaint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        _: Bounds<Pixels>,
        _: &mut (),
        _: &mut Window,
        _: &mut App,
    ) {
    }

    fn paint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        _: Bounds<Pixels>,
        _: &mut (),
        _: &mut (),
        _: &mut Window,
        _: &mut App,
    ) {
    }

    fn a11y_role(&self) -> Option<gpui::Role> {
        Some(gpui::Role::GenericContainer)
    }

    fn a11y_synthetic_children(&mut self, _: &mut (), builder: &mut gpui::A11ySubtreeBuilder) {
        if let Some(host) = builder.ancestor_node(self.role)
            && host.label().is_none()
        {
            host.set_label(self.name.to_string());
        }
    }
}

/// A zero-size element that writes what assistive technology needs onto
/// the toolkit composite around it, from inside it: `write` gets the
/// builder while the composite's nodes (its row, its list) are still open,
/// as [`name_enclosing`] does for a name. Its own node is a generic
/// container, which AccessKit's platform adapters leave out.
pub(crate) fn a11y_host(
    id: impl Into<ElementId>,
    write: impl FnOnce(&mut gpui::A11ySubtreeBuilder) + 'static,
) -> impl IntoElement {
    A11yHost {
        id: id.into(),
        write: Some(Box::new(write)),
    }
}

type A11yWrite = Box<dyn FnOnce(&mut gpui::A11ySubtreeBuilder)>;

struct A11yHost {
    id: ElementId,
    write: Option<A11yWrite>,
}

impl IntoElement for A11yHost {
    type Element = Self;

    fn into_element(self) -> Self {
        self
    }
}

impl Element for A11yHost {
    type RequestLayoutState = ();
    type PrepaintState = ();

    fn id(&self) -> Option<ElementId> {
        Some(self.id.clone())
    }

    fn source_location(&self) -> Option<&'static std::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, ()) {
        (window.request_layout(gpui::Style::default(), [], cx), ())
    }

    fn prepaint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        _: Bounds<Pixels>,
        _: &mut (),
        _: &mut Window,
        _: &mut App,
    ) {
    }

    fn paint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        _: Bounds<Pixels>,
        _: &mut (),
        _: &mut (),
        _: &mut Window,
        _: &mut App,
    ) {
    }

    fn a11y_role(&self) -> Option<gpui::Role> {
        Some(gpui::Role::GenericContainer)
    }

    fn a11y_synthetic_children(&mut self, _: &mut (), builder: &mut gpui::A11ySubtreeBuilder) {
        if let Some(write) = self.write.take() {
            write(builder);
        }
    }
}

/// A zero-size focusable element that is not a Tab stop and has no
/// accessibility node (it has no ID): it only marks a place in the order.
fn marker(handle: &FocusHandle) -> gpui::Div {
    div().track_focus(handle)
}

/// A mask that shows nothing: an element painted under it is in the frame
/// (focus, keys, accessibility) but out of sight and out of the mouse's
/// reach.
fn out_of_sight_mask(bounds: Bounds<Pixels>) -> gpui::ContentMask<Pixels> {
    gpui::ContentMask {
        bounds: Bounds::new(bounds.origin, gpui::Size::default()),
    }
}

fn place_marker(
    handle: &FocusHandle,
    origin: gpui::Point<Pixels>,
    window: &mut Window,
    cx: &mut App,
) -> AnyElement {
    let mut marker = marker(handle).into_any_element();
    marker.layout_as_root(
        size(AvailableSpace::MinContent, AvailableSpace::MinContent),
        window,
        cx,
    );
    marker.prepaint_at(origin, window, cx);
    marker
}

/// [`named_layer`] for a toolkit popover's `content` closure.
pub(crate) fn layered<E: IntoElement>(
    id: impl Into<ElementId>,
    name: impl Into<SharedString>,
    content: impl Fn(
        &mut gpui::base::PopoverState,
        &mut Window,
        &mut gpui::Context<gpui::base::PopoverState>,
    ) -> E
    + 'static,
) -> impl Fn(
    &mut gpui::base::PopoverState,
    &mut Window,
    &mut gpui::Context<gpui::base::PopoverState>,
) -> ListItem
+ 'static {
    let id = id.into();
    let name = name.into();
    move |state, window, cx| named_layer(id.clone(), name.clone(), content(state, window, cx))
}

impl IntoElement for ListItem {
    type Element = Self;

    fn into_element(self) -> Self {
        self
    }
}

impl Element for ListItem {
    type RequestLayoutState = ();
    type PrepaintState = ();

    fn id(&self) -> Option<ElementId> {
        match &self.owner {
            Owner::Item(..) => None,
            Owner::Layer(id) => Some(id.clone()),
        }
    }

    fn source_location(&self) -> Option<&'static std::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        id: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, ()) {
        if self.handles.is_none() {
            let handles = window.with_element_state(
                id.expect("a popover layer has an ID"),
                |handles: Option<ItemHandles>, _| {
                    let handles = handles.unwrap_or_else(|| ItemHandles {
                        container: cx.focus_handle(),
                        start: cx.focus_handle(),
                        end: cx.focus_handle(),
                    });
                    (handles.clone(), handles)
                },
            );
            self.handles = Some(handles);
        }
        (self.child.request_layout(window, cx), ())
    }

    fn prepaint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _: &mut (),
        window: &mut Window,
        cx: &mut App,
    ) {
        let handles = self.handles.clone().expect("laid out");
        window.set_focus_handle(&handles.container, cx);
        match &self.owner {
            Owner::Item(tab, ix) => tab.painted.borrow_mut().push(*ix),
            Owner::Layer(_) => LAYERS.with_borrow_mut(|layers| {
                layers.retain(|[container, ..]| container.upgrade().is_some());
                let known = layers.iter().any(|[container, ..]| {
                    container.upgrade().as_ref() == Some(&handles.container)
                });
                if !known {
                    layers.push([
                        handles.container.downgrade(),
                        handles.start.downgrade(),
                        handles.end.downgrade(),
                    ]);
                }
            }),
        }
        self.namer = self.name.clone().map(|name| {
            let mut namer = NameHost {
                role: gpui::Role::Dialog,
                name,
            }
            .into_any_element();
            namer.layout_as_root(
                size(AvailableSpace::MinContent, AvailableSpace::MinContent),
                window,
                cx,
            );
            namer.prepaint_at(bounds.origin, window, cx);
            namer
        });
        let start = place_marker(&handles.start, bounds.origin, window, cx);
        self.child.prepaint(window, cx);
        let end = place_marker(&handles.end, bounds.origin, window, cx);
        self.markers = Some((start, end));
    }

    fn paint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        _: Bounds<Pixels>,
        _: &mut (),
        _: &mut (),
        window: &mut Window,
        cx: &mut App,
    ) {
        let Some((start, end)) = self.markers.as_mut() else {
            return;
        };
        if let Some(namer) = self.namer.as_mut() {
            namer.paint(window, cx);
        }
        start.paint(window, cx);
        self.child.paint(window, cx);
        end.paint(window, cx);
    }
}

/// The list element: the `KitList` key context, the Tab handlers, and the
/// per-frame bookkeeping around the GPUI list.
pub struct KitList {
    pub(crate) id: ElementId,
    pub(crate) child: AnyElement,
    pub(crate) build: BuildItem,
    pub(crate) slot: Rc<RefCell<Option<Rc<ListTab>>>>,
    pub(crate) list: ListState,
    pub(crate) items: Option<TabItems>,
    /// The view placed the list for this frame.
    pub(crate) placed: bool,
}

impl IntoElement for KitList {
    type Element = Self;

    fn into_element(self) -> Self {
        self
    }
}

impl Element for KitList {
    type RequestLayoutState = ();
    /// The gates' markers, placed around the items, and the item kept in
    /// the frame for its focus.
    type PrepaintState = Option<(AnyElement, AnyElement, Option<AnyElement>)>;

    fn id(&self) -> Option<ElementId> {
        Some(self.id.clone())
    }

    fn source_location(&self) -> Option<&'static std::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        id: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, ()) {
        let tab = window.with_element_state(
            id.expect("a kit list has an ID"),
            |tab: Option<Rc<ListTab>>, _| {
                let tab = tab.unwrap_or_default();
                (tab.clone(), tab)
            },
        );
        self.slot.replace(Some(tab));
        (self.child.request_layout(window, cx), ())
    }

    fn prepaint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _: &mut (),
        window: &mut Window,
        cx: &mut App,
    ) -> Option<(AnyElement, AnyElement, Option<AnyElement>)> {
        let Some(tab) = self.slot.borrow().clone() else {
            self.child.prepaint(window, cx);
            return None;
        };
        let traversal = Traversal {
            tab: tab.clone(),
            list: self.list.clone(),
            items: self.items.clone(),
        };
        // Tab from outside landed on a gate in the last frame: bring the
        // entry item into view before the list lays out, to enter it once
        // drawn (as within the list).
        let focused = window.focused(cx);
        if let Some(side) = tab.entered_by_gate(focused.as_ref())
            && tab.pending.get().is_none()
        {
            match traversal.entry(side) {
                Some(ix) => traversal.bring(ix, side, focused.as_ref()),
                None => {
                    // Nothing to enter any more: go on past the list.
                    let gate = focused.clone();
                    window.defer(cx, move |window, cx| {
                        if window.focused(cx) == gate {
                            advance(matches!(side, Side::Start), window, cx);
                        }
                    });
                }
            }
        }
        // The toolkit's Tab from outside the list landed in it: on the first
        // stop drawn (Shift+Tab: the last), or on a popover one of its items
        // hosts. Enter the list where a document would, at its first stop
        // in list order (Shift+Tab: its last).
        if !tab.held_focus.get()
            && let Some(focus) = focused.as_ref()
            && let Some(forward) = tab_landed_on(focus)
            && (tab.in_any_popover(focus, window) || tab.item_of(focus, window).is_some())
        {
            LAST_TAB.set(None);
            let landed = focus.clone();
            let traversal = traversal.clone();
            // As of now: this frame's paint clears it once focus is inside.
            let wheeled = tab.wheeled.get();
            window.defer(cx, move |window, cx| {
                if window.focused(cx).as_ref() == Some(&landed) {
                    traversal.enter_from_outside(forward, wheeled, window, cx);
                }
            });
        }
        // The item that holds focus, as of the last frame (focus may have
        // moved within it, into a popover it hosts, since).
        let holder = focused
            .as_ref()
            .and_then(|focus| tab.item_of(focus, window));
        let count = self.list.item_count();
        tab.painted.borrow_mut().clear();
        tab.items.borrow_mut().retain(|ix, _| *ix < count);
        let wheel = !self.placed
            && tab
                .settled
                .get()
                .is_some_and(|settled| settled != self.list.logical_scroll_top());
        if wheel && !tab.held_focus.get() {
            tab.wheeled.set(true);
        }
        let moved = self.placed || wheel;
        let outer = OWNER_MOVED.replace(moved);
        self.child.prepaint(window, cx);
        OWNER_MOVED.set(outer);
        // The item that holds focus is no longer drawn. Keep it in the frame,
        // out of sight, as GPUI does for items whose focus handles a view
        // registered: otherwise the focused element would leave the frame
        // and the keyboard would reach nothing. If the wheel (or the view)
        // moved the list, the item stays out of sight and Tab goes on from
        // it as from any item; if a layout change pushed it out (a new text
        // size), the list brings it back into view, as every scroll area
        // does for its focused control.
        let shifted = self.placed
            || tab
                .painted_top
                .get()
                .is_some_and(|top| top != self.list.logical_scroll_top());
        let missing = holder.filter(|ix| *ix < count && !tab.is_drawn(*ix));
        match missing {
            None => tab.away.set(None),
            // Kept out of sight since the list moved away from it.
            Some(ix) if tab.away.get() == Some(ix) => {}
            Some(ix) if shifted => tab.away.set(Some(ix)),
            Some(ix) => {
                tab.away.set(None);
                if super::focus_scroll::show_list_item(&self.list, ix) {
                    tab.revealed(&self.list);
                    window.defer(cx, |window, _| window.refresh());
                }
            }
        }
        // Keep the state of popovers whose items went out of view.
        let hosting: Vec<usize> = tab.hosting.borrow().iter().copied().collect();
        for ix in hosting {
            if ix >= count {
                tab.hosting.borrow_mut().remove(&ix);
            } else if !tab.is_drawn(ix) && missing != Some(ix) {
                let mut item = (self.build)(ix, window, cx);
                item.layout_as_root(
                    size(
                        AvailableSpace::Definite(bounds.size.width),
                        AvailableSpace::MinContent,
                    ),
                    window,
                    cx,
                );
            }
        }
        let kept = missing.map(|ix| {
            let mut item = (self.build)(ix, window, cx);
            let width = bounds.size.width;
            item.layout_as_root(
                size(AvailableSpace::Definite(width), AvailableSpace::MinContent),
                window,
                cx,
            );
            super::focus_scroll::out_of_sight(window, |window| {
                window.with_content_mask(Some(out_of_sight_mask(bounds)), |window| {
                    item.prepaint_at(bounds.bottom_left(), window, cx);
                });
            });
            item
        });
        // The gates are Tab stops only while no drawn item is a named one.
        let open = traversal.gates_open();
        let gates = tab.gates(cx);
        let head = gates.head.tab_stop(open);
        let tail = gates.tail.tab_stop(open);
        Some((
            place_marker(&head, bounds.origin, window, cx),
            place_marker(&tail, bounds.origin, window, cx),
            kept,
        ))
    }

    fn paint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _: &mut (),
        gates: &mut Option<(AnyElement, AnyElement, Option<AnyElement>)>,
        window: &mut Window,
        cx: &mut App,
    ) {
        let Some(tab) = self.slot.borrow().clone() else {
            self.child.paint(window, cx);
            return;
        };
        let traversal = Traversal {
            tab,
            list: self.list.clone(),
            items: self.items.clone(),
        };
        window.set_key_context(gpui::KeyContext::parse(CONTEXT).expect("a valid key context"));
        for (action, forward) in [
            (std::any::TypeId::of::<NextInList>(), true),
            (std::any::TypeId::of::<PreviousInList>(), false),
        ] {
            let traversal = traversal.clone();
            window.on_action(action, move |_, phase, window, cx| {
                // The toolkit root's Tab binding is not reached once this
                // deeper one matched: outside an item, take its step here.
                if phase == DispatchPhase::Bubble && !traversal.step(forward, window, cx) {
                    advance(forward, window, cx);
                }
            });
        }
        let (head, tail, kept) = match gates.as_mut() {
            Some((head, tail, kept)) => (Some(head), Some(tail), kept.as_mut()),
            None => (None, None, None),
        };
        super::focus_scroll::hold_list_wheel(&self.list, window);
        if let Some(head) = head {
            head.paint(window, cx);
        }
        self.child.paint(window, cx);
        if let Some(kept) = kept {
            window.with_content_mask(Some(out_of_sight_mask(bounds)), |window| {
                kept.paint(window, cx);
            });
        }
        if let Some(tail) = tail {
            tail.paint(window, cx);
        }
        traversal
            .tab
            .settled
            .set(Some(self.list.logical_scroll_top()));
        traversal
            .tab
            .painted_top
            .set(Some(self.list.logical_scroll_top()));
        let painted = traversal.tab.painted.borrow().clone();
        for ix in painted {
            let open = traversal.tab.open_popover(ix, window).is_some();
            let mut hosting = traversal.tab.hosting.borrow_mut();
            if open {
                hosting.insert(ix);
            } else {
                hosting.remove(&ix);
            }
        }
        let held = window
            .focused(cx)
            .is_some_and(|focus| traversal.tab.holds(&focus, window));
        traversal.tab.held_focus.set(held);
        if held {
            traversal.tab.wheeled.set(false);
        }
        traversal.resolve_pending(window, cx);
    }
}
