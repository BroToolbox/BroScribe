//! Keyboard focus in scroll areas.
//!
//! Construction rules (docs/design.md, "Keyboard focus in scroll areas"):
//!
//! 1. Every scrolling region is a kit scroll area: [`scroll_y`] for a div,
//!    [`virtual_list`] for a GPUI list and [`super::DialogBody`] for a dialog.
//!    A scroll area is always a reveal scope; there is no other way to scroll.
//!    An area that holds only text is a text region
//!    ([`ScrollArea::text_region`]), a Tab stop of its own while it overflows.
//!    Tab moves through a virtual list's items drawn or not (`list_tab`).
//!    A list's state comes from [`list_state`], which lays out rows past the
//!    viewport so the wheel reaches every row, and the wheel moves one area
//!    at a time.
//! 2. Every kit control is a reveal target. A custom focusable element wraps
//!    itself in [`focus_target`] (or [`focus_context`] to bring its card).
//! 3. When focus enters a target, or a layout change pushes the focused
//!    target out of view, each enclosing scroll area scrolls the least that
//!    shows the target and its focus ring, from the innermost outwards. In a
//!    frame where a view placed a list (or the person's wheel moved it), the
//!    list keeps that place: one owner per frame.
//!
//! A source check in `ui.rs` fails on a bare scroll outside this file, and
//! every scroll area's ID must name the Tab-through test that covers it.

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use super::list_tab::{self, KitList, ListItem, ListTab, TabItems};
use gpui::base::ElementExt as _;
use gpui::component::scroll::{Scrollbar, ScrollbarHandle};
use gpui::{
    AnyElement, App, Bounds, Div, Element, ElementId, GlobalElementId, InspectorElementId,
    InteractiveElement, Interactivity, IntoElement, LayoutId, ListState, ParentElement, Pixels,
    ScrollHandle, SharedString, Stateful, StatefulInteractiveElement, StyleRefinement, Styled,
    WeakFocusHandle, Window, div, px,
};

/// How far a focus treatment paints outside its control: gpui-component's
/// ring band and the kit's `focus_ring` band are both 3 px. A reveal shows
/// the control dilated by this much so the ring is never clipped.
pub(crate) const RING_OUTSET: Pixels = px(3.);

/// Draw the scrollbar alongside the kit scroll area. GPUI Kit's
/// `ScrollableElement::vertical_scrollbar` also scrolls the parent on Tab
/// before our reveal pass, leaving the focus ring outside the viewport.
/// Only the kit knows about ring space, nested areas and manual scrolling.
#[track_caller]
pub(crate) fn vertical_scrollbar(handle: &(impl ScrollbarHandle + Clone)) -> Div {
    div()
        .absolute()
        .inset_0()
        .debug_selector(|| "scrollbar-overlay".into())
        .child(Scrollbar::vertical(handle).viewport_from_layout())
}

enum Kind {
    Target { include_context: bool },
    Scope(ElementId, Scroll),
}

#[derive(Clone)]
enum Scroll {
    Div(ScrollHandle),
    List(ListState),
    Suspended,
}

// App targets travel only to app scroll scopes. GPUI virtual lists have a
// separate autoscroll channel that can retry prepaint, including accessibility
// registration. A control on its own must not trigger that list retry.
thread_local! {
    static REVEAL: Cell<Option<Reveal>> = const { Cell::new(None) };
}

#[derive(Clone, Copy, Default)]
struct Reveal {
    control: Option<Bounds<Pixels>>,
    context: Option<Bounds<Pixels>>,
}

impl Reveal {
    /// What to show: the control's card when it fits, else the control.
    /// A control taller than the viewport shows the caret it asked for.
    fn target(
        self,
        control: Bounds<Pixels>,
        viewport: Bounds<Pixels>,
        native: Option<Bounds<Pixels>>,
    ) -> Bounds<Pixels> {
        if let Some(context) = self
            .context
            .map(|context| context.union(&control))
            .filter(|context| context.size.height <= viewport.size.height)
        {
            return context;
        }
        if control.size.height > viewport.size.height
            && let Some(native) = native.filter(|native| native.intersects(&control))
        {
            return native.dilate(RING_OUTSET);
        }
        control
    }
}

struct RevealScope(Option<Reveal>);

impl RevealScope {
    fn enter() -> Self {
        Self(REVEAL.replace(Some(Reveal::default())))
    }

    fn measured(&self) -> Reveal {
        REVEAL.get().expect("a reveal pass is active")
    }
}

impl Drop for RevealScope {
    fn drop(&mut self) {
        REVEAL.set(self.0);
    }
}

fn offer_target(control: Bounds<Pixels>, context: Option<Bounds<Pixels>>) {
    if let Some(mut reveal) = REVEAL.get() {
        reveal.control.get_or_insert(control);
        if let Some(context) = context {
            reveal.context.get_or_insert(context);
        }
        REVEAL.set(Some(reveal));
    }
}

/// The focus a scope saw in its last frame, where its target sat in the
/// scrolled content, and whether the target was fully visible.
#[derive(Default)]
struct LastFocus {
    focus: Option<WeakFocusHandle>,
    position: Option<Pixels>,
    visible: bool,
    /// The area's viewport height then: a window made shorter moves no
    /// content, yet can leave the focused control below the viewport.
    height: Option<Pixels>,
}

pub struct FocusScroll {
    child: AnyElement,
    kind: Kind,
    /// A virtual list item's index, so an item focused outside the list's
    /// viewport (drawn by GPUI at a stand-in place) is revealed by index,
    /// and its list's Tab state, told when a reveal moved the list.
    item: Option<(usize, Option<Rc<ListTab>>)>,
}

impl FocusScroll {
    fn at_index(mut self, ix: usize, tab: Option<Rc<ListTab>>) -> Self {
        self.item = Some((ix, tab));
        self
    }

    /// Record the new focus while an explicit navigation owns the scroll.
    pub(crate) fn suspend_reveal(mut self, suspend: bool) -> Self {
        if suspend && let Kind::Scope(_, scroll) = &mut self.kind {
            *scroll = Scroll::Suspended;
        }
        self
    }
}

/// Mark the smallest unit that should be visible when it or a child receives focus.
/// The wrapper forwards the child's layout unchanged and adds no Tab stop.
pub(crate) fn focus_target(child: impl IntoElement) -> FocusScroll {
    FocusScroll {
        child: child.into_any_element(),
        kind: Kind::Target {
            include_context: false,
        },
        item: None,
    }
}

/// Keep a control and its contextual card together when the card fits.
pub(crate) fn focus_context(child: impl IntoElement) -> FocusScroll {
    FocusScroll {
        child: child.into_any_element(),
        kind: Kind::Target {
            include_context: true,
        },
        item: None,
    }
}

/// A list box that holds focus reveals the start of its active row.
pub(crate) fn reveal_active_row_start(heading: Div) -> Div {
    heading.on_prepaint(|bounds, window, _| {
        let target = bounds.dilate(RING_OUTSET);
        #[cfg(test)]
        trace::target(window.window_handle().window_id(), target);
        #[cfg(not(test))]
        let _ = window;
        offer_target(target, None);
    })
}

/// Reveal a nested focus target in a virtual list after the current frame.
/// [`virtual_list`] wraps every item in one; a view only calls this for a
/// part of an item that needs its own suspension.
pub(crate) fn focus_list_item(
    id: impl Into<ElementId>,
    list: &ListState,
    child: impl IntoElement,
) -> FocusScroll {
    FocusScroll {
        child: child.into_any_element(),
        kind: Kind::Scope(id.into(), Scroll::List(list.clone())),
        item: None,
    }
}

/// The least a kit list lays out past its viewport. GPUI counts a row it has
/// not measured as empty and measures only what it lays out, so a list that
/// lays out nothing past its viewport ends its scroll range at the last row
/// measured on its first frame: the wheel could not go further.
pub(crate) const LIST_OVERDRAW: Pixels = px(200.);

/// The state of a kit virtual list (clippy.toml holds every list to it):
/// it lays out at least [`LIST_OVERDRAW`] past its viewport, so the wheel
/// reaches every row.
#[expect(clippy::disallowed_methods, reason = "the one caller")]
pub(crate) fn list_state(alignment: gpui::ListAlignment, overdraw: Pixels) -> ListState {
    ListState::new(0, alignment, overdraw.max(LIST_OVERDRAW))
}

/// Scroll `list` so item `ix` shows, when it is out of view; whether the
/// list moved. A row the list has not measured goes to the top: GPUI's
/// reveal counts such rows as empty.
pub(crate) fn show_list_item(list: &ListState, ix: usize) -> bool {
    if ix >= list.item_count() {
        return false;
    }
    let above = list.item_is_above_viewport(ix);
    let below = list.item_is_below_viewport(ix);
    if above.is_none() || below.is_none() {
        list.scroll_to(gpui::ListOffset {
            item_ix: ix,
            offset_in_item: Pixels::ZERO,
        });
    } else if above == Some(true) || below == Some(true) {
        list.scroll_to_reveal_item(ix);
    } else {
        return false;
    }
    true
}

/// Prepaint `f` out of sight: it offers no reveal target and asks no area
/// to scroll (an item kept in the frame only to keep its focus).
pub(super) fn out_of_sight<R>(window: &mut Window, f: impl FnOnce(&mut Window) -> R) -> R {
    let capture = RevealScope::enter();
    let outside = window.take_autoscroll();
    let result = f(window);
    window.take_autoscroll();
    if let Some(outside) = outside {
        window.request_autoscroll(outside);
    }
    drop(capture);
    result
}

/// A GPUI virtual list whose every item is a reveal scope and, when no
/// control inside it is, the reveal target: a row is the unit a list shows.
/// The list as a whole is a reveal target for any scroll area around it.
/// Tab and Shift+Tab move through its items whether they are drawn or not
/// (see `list_tab`).
pub(crate) fn virtual_list(
    id: impl Into<ElementId>,
    state: &ListState,
    render: impl FnMut(usize, &mut Window, &mut App) -> AnyElement + 'static,
) -> VirtualList {
    let id = id.into();
    let items = state.clone();
    let slot: Rc<RefCell<Option<Rc<ListTab>>>> = Rc::default();
    let item_slot = slot.clone();
    let item_id = id.clone();
    let render = RefCell::new(render);
    // The list draws its items with this; the list element also draws the
    // item that holds focus with it when the wheel moved that item away.
    let build: list_tab::BuildItem = Rc::new(move |ix, window, cx| {
        let tab = item_slot.borrow().clone();
        // GPUI lays each item out on its own, as a root: an item whose
        // width is automatic would be only as wide as its content, its
        // selection, ring and pointer target ending short of the list's
        // edge. Every item fills the list's width, as rows of a plain list
        // stretch across it.
        let row = div().w_full().child((render.borrow_mut())(ix, window, cx));
        let item = focus_list_item((item_id.clone(), ix.to_string()), &items, focus_target(row))
            .at_index(ix, tab.clone())
            .into_any_element();
        match tab {
            Some(tab) => ListItem::new(tab, ix, item, cx).into_any_element(),
            None => item,
        }
    });
    let draw = build.clone();
    #[expect(clippy::disallowed_methods, reason = "the one caller")]
    let list = gpui::list(state.clone(), move |ix, window, cx| draw(ix, window, cx));
    VirtualList {
        list,
        build,
        id,
        slot,
        state: state.clone(),
        tab_items: None,
        placed: false,
    }
}

/// See [`virtual_list`]. Styling forwards to the GPUI list.
pub struct VirtualList {
    list: gpui::List,
    build: list_tab::BuildItem,
    id: ElementId,
    slot: Rc<RefCell<Option<Rc<ListTab>>>>,
    state: ListState,
    tab_items: Option<TabItems>,
    placed: bool,
}

impl VirtualList {
    /// The items that hold Tab stops (a row with its own controls, a page
    /// header or card drawn as an item, the selected row of a list whose one
    /// stop it is). Tab scrolls such an item into view when it is not drawn,
    /// from inside the list and from outside it; an item the view does not
    /// name is passed over unless it is drawn.
    pub(crate) fn tab_items(mut self, holds_stops: impl Fn(usize) -> bool + 'static) -> Self {
        self.tab_items = Some(Rc::new(holds_stops));
        self
    }

    /// The view positioned the list for this frame (restoring a place,
    /// following playback, jumping to a match): the frame's position is the
    /// view's, and focus that changed with it is recorded, not revealed.
    pub(crate) fn placed_by_view(mut self, placed: bool) -> Self {
        self.placed = placed;
        self
    }
}

impl Styled for VirtualList {
    fn style(&mut self) -> &mut StyleRefinement {
        self.list.style()
    }
}

impl IntoElement for VirtualList {
    type Element = KitList;

    fn into_element(mut self) -> KitList {
        // A list's own scroll range and scrollbar leave out its vertical
        // padding; its rows reveal their rings within the viewport instead.
        ring_room(self.list.style(), false);
        KitList {
            id: (self.id, "tab").into(),
            child: focus_target(self.list).into_any_element(),
            build: self.build,
            slot: self.slot,
            list: self.state,
            items: self.tab_items,
            placed: self.placed,
        }
    }
}

/// A scroll area has no minimum height of its own, so in a flex column it
/// would shrink to nothing before the area around it scrolled, hiding its
/// controls where no reveal can show them. An area capped with a maximum
/// height, which the view did not ask to grow or shrink, keeps its height
/// up to that cap and lets the enclosing area scroll instead.
fn keep_capped_height(style: &mut StyleRefinement) {
    if style.max_size.height.is_some() && style.flex_grow.is_none() && style.flex_shrink.is_none() {
        style.flex_shrink = Some(0.);
    }
}

/// A scroll area clips at its edges, focus rings included. Where the view
/// set no padding, leave room for the ring of a control placed at the edge.
fn ring_room(style: &mut StyleRefinement, vertical: bool) {
    let padding = &mut style.padding;
    let mut sides = vec![&mut padding.right, &mut padding.left];
    if vertical {
        sides.extend([&mut padding.top, &mut padding.bottom]);
    }
    for side in sides {
        side.get_or_insert(RING_OUTSET.into());
    }
}

/// gpui-component's uniform-height virtual rows as a reveal scope over the
/// rows' scroll handle.
pub(crate) fn virtual_rows<R: IntoElement, V: gpui::Render>(
    view: gpui::Entity<V>,
    id: impl Into<ElementId>,
    sizes: std::rc::Rc<Vec<gpui::Size<Pixels>>>,
    handle: &gpui::component::VirtualListScrollHandle,
    render: impl 'static
    + Fn(&mut V, std::ops::Range<usize>, &mut Window, &mut gpui::Context<V>) -> Vec<R>,
) -> VirtualRows {
    let id = id.into();
    #[expect(clippy::disallowed_methods, reason = "the one caller")]
    let list = gpui::component::v_virtual_list(view, id.clone(), sizes, render);
    VirtualRows {
        list: list.track_scroll(handle),
        id,
        scroll: handle.base_handle().clone(),
    }
}

/// See [`virtual_rows`]. Styling forwards to the rows.
pub struct VirtualRows {
    list: gpui::component::VirtualList,
    id: ElementId,
    scroll: ScrollHandle,
}

impl Styled for VirtualRows {
    fn style(&mut self) -> &mut StyleRefinement {
        self.list.style()
    }
}

impl IntoElement for VirtualRows {
    type Element = FocusScroll;

    fn into_element(self) -> FocusScroll {
        FocusScroll {
            child: self.list.into_any_element(),
            kind: Kind::Scope((self.id, "reveal").into(), Scroll::Div(self.scroll)),
            item: None,
        }
    }
}

/// A vertical scroll area that reveals the focused control. It keeps its
/// own scroll offset unless the view supplies a handle with
/// [`ScrollArea::track_scroll`] to read or set the offset.
pub(crate) fn scroll_y(id: impl Into<ElementId>) -> ScrollArea {
    let id = id.into();
    ScrollArea {
        div: Some(div().id(id.clone())),
        id,
        handle: None,
        scrolls: true,
        focus: None,
        text: None,
        region: None,
    }
}

/// See [`scroll_y`]. Builder methods forward to the scrolling div.
pub struct ScrollArea {
    id: ElementId,
    div: Option<Stateful<Div>>,
    handle: Option<ScrollHandle>,
    scrolls: bool,
    /// The area's own focus handle, when the area itself is a Tab stop
    /// (a list box that moves a selection with the arrow keys).
    focus: Option<gpui::FocusHandle>,
    /// The accessible name of an area that holds only text; see
    /// [`ScrollArea::text_region`].
    text: Option<SharedString>,
    region: Option<TextRegion>,
}

impl ScrollArea {
    /// Make a div that a view builds across several branches the scroll
    /// area. The area takes the div's ID.
    pub(crate) fn from_div(div: Stateful<Div>) -> Self {
        let id = Element::id(&div).expect("a stateful div has an ID");
        ScrollArea {
            div: Some(div),
            id,
            handle: None,
            scrolls: true,
            focus: None,
            text: None,
            region: None,
        }
    }

    /// Share the scroll offset with the view.
    pub(crate) fn track_scroll(mut self, handle: &ScrollHandle) -> Self {
        self.handle = Some(handle.clone());
        self
    }

    /// Layouts that scroll only in some states pass `false` for the others;
    /// the area then lets its content overflow and keeps its reveal scope.
    pub(crate) fn scrolls(mut self, scrolls: bool) -> Self {
        self.scrolls = scrolls;
        self
    }

    /// An area that holds only text, with no control to Tab to, cannot be
    /// scrolled from the keyboard on its own (WCAG 2.1.1). While its text
    /// overflows, the area itself is one Tab stop: a region with this name,
    /// a focus ring drawn as its own border, and Up, Down, Page Up, Page
    /// Down, Home and End to scroll it (then the areas around it, once it
    /// is at its end). While its text fits, it is not a stop, as nothing is
    /// out of view.
    pub(crate) fn text_region(mut self, name: impl Into<SharedString>) -> Self {
        self.text = Some(name.into());
        self
    }

    fn div(&mut self) -> &mut Stateful<Div> {
        self.div.as_mut().expect("a scroll area is built once")
    }
}

/// What a text region keeps across frames.
#[derive(Clone)]
struct TextRegion {
    focus: gpui::FocusHandle,
    /// The scroll areas around it, innermost first, as of its last frame.
    enclosing: Rc<RefCell<Vec<Scroll>>>,
}

thread_local! {
    /// The scroll areas around the element being prepainted, outermost first.
    static ENCLOSING: RefCell<Vec<Scroll>> = const { RefCell::new(Vec::new()) };
}

/// Scroll `scroll` by `delta` (positive shows what is above), clamped to
/// its range; whether it moved.
fn scroll_by(scroll: &Scroll, delta: Pixels) -> bool {
    match scroll {
        Scroll::Div(handle) => {
            let mut offset = handle.offset();
            let before = offset.y;
            offset.y = (offset.y + delta).clamp(-handle.max_offset().y, Pixels::ZERO);
            if (offset.y - before).abs() < px(0.5) {
                return false;
            }
            handle.set_offset(offset);
            true
        }
        Scroll::List(list) => {
            let before = list.logical_scroll_top();
            list.scroll_by(-delta);
            list.logical_scroll_top() != before
        }
        Scroll::Suspended => false,
    }
}

/// Where an area stands, to tell whether the wheel moved it.
#[derive(Clone, Copy, PartialEq)]
enum Place {
    Div(gpui::Point<Pixels>),
    List(gpui::ListOffset),
}

fn place_of(scroll: &Scroll) -> Option<Place> {
    match scroll {
        Scroll::Div(handle) => Some(Place::Div(handle.offset())),
        Scroll::List(list) => Some(Place::List(list.logical_scroll_top())),
        Scroll::Suspended => None,
    }
}

/// One wheel turn moves one area. GPUI scrolls every area under the pointer
/// with the same wheel event, so turning the wheel over a list inside a
/// scrolling page moved both and the list slid away from the pointer. An
/// area the wheel moved keeps the event from the areas around it; at its
/// end the wheel goes on to them. Call before the area's own content paints,
/// so this runs after the area's own wheel handler.
fn hold_wheel(scroll: Scroll, window: &mut Window) {
    let before: Rc<Cell<Option<Place>>> = Rc::default();
    window.on_mouse_event({
        let (before, scroll) = (before.clone(), scroll.clone());
        move |_: &gpui::ScrollEvent, phase, _, _| {
            if phase == gpui::DispatchPhase::Capture {
                before.set(place_of(&scroll));
            }
        }
    });
    window.on_mouse_event(move |_: &gpui::ScrollEvent, phase, _, cx| {
        if phase == gpui::DispatchPhase::Bubble
            && before
                .take()
                .is_some_and(|before| Some(before) != place_of(&scroll))
        {
            cx.stop_propagation();
        }
    });
}

/// [`hold_wheel`] for a kit virtual list.
pub(super) fn hold_list_wheel(list: &ListState, window: &mut Window) {
    hold_wheel(Scroll::List(list.clone()), window);
}

/// A text region's keys: scroll it, then the areas around it.
fn text_region_keys(
    focus: gpui::FocusHandle,
    own: ScrollHandle,
    enclosing: Rc<RefCell<Vec<Scroll>>>,
) -> impl Fn(&gpui::KeyDownEvent, &mut Window, &mut App) + 'static {
    move |event, window, cx| {
        if !focus.is_focused(window) || event.keystroke.modifiers.modified() {
            return;
        }
        let line = window.rem_size() * 2.;
        let page = (own.bounds().size.height - line).max(line);
        let far = px(1e6);
        let delta = match event.keystroke.key.as_str() {
            "up" => line,
            "down" => -line,
            "pageup" => page,
            "pagedown" => -page,
            "home" => far,
            "end" => -far,
            _ => return,
        };
        let moved = std::iter::once(Scroll::Div(own.clone()))
            .chain(enclosing.borrow().iter().cloned())
            .any(|scroll| scroll_by(&scroll, delta));
        if moved {
            window.refresh();
        }
        cx.stop_propagation();
    }
}

impl Styled for ScrollArea {
    fn style(&mut self) -> &mut StyleRefinement {
        self.div().style()
    }
}

impl InteractiveElement for ScrollArea {
    fn interactivity(&mut self) -> &mut Interactivity {
        self.div().interactivity()
    }

    fn track_focus(mut self, focus_handle: &gpui::FocusHandle) -> Self {
        self.focus = Some(focus_handle.clone());
        self.div = self.div.take().map(|div| div.track_focus(focus_handle));
        self
    }
}

impl StatefulInteractiveElement for ScrollArea {}

impl ParentElement for ScrollArea {
    fn extend(&mut self, children: impl IntoIterator<Item = AnyElement>) {
        self.div().extend(children);
    }
}

impl Element for ScrollArea {
    type RequestLayoutState = Option<AnyElement>;
    type PrepaintState = ();

    fn id(&self) -> Option<ElementId> {
        Some((self.id.clone(), "reveal").into())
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
    ) -> (LayoutId, Option<AnyElement>) {
        let handle = match &self.handle {
            Some(handle) => handle.clone(),
            None => window.with_element_state(
                id.expect("a scroll area has an ID"),
                |handle: Option<ScrollHandle>, _| {
                    let handle = handle.unwrap_or_default();
                    (handle.clone(), handle)
                },
            ),
        };
        self.handle = Some(handle.clone());
        let mut area = self
            .div
            .take()
            .expect("a scroll area is laid out once")
            .track_scroll(&handle);
        if self.scrolls {
            ring_room(area.style(), true);
            keep_capped_height(area.style());
            #[expect(clippy::disallowed_methods, reason = "the kit's scroll area")]
            let scrolled = area.overflow_y_scroll();
            area = scrolled;
        }
        // Whether the text overflowed is known from the last layout; a new
        // area becomes a stop on its second frame.
        if let Some(name) = self.text.clone()
            && self.scrolls
        {
            let region = window.with_element_state(
                id.expect("a scroll area has an ID"),
                |region: Option<TextRegion>, _| {
                    let region = region.unwrap_or_else(|| TextRegion {
                        focus: cx.focus_handle(),
                        enclosing: Rc::default(),
                    });
                    (region.clone(), region)
                },
            );
            self.region = Some(region.clone());
            if handle.max_offset().y > px(0.5) {
                let focus = region.focus.clone().tab_index(0).tab_stop(true);
                self.focus = Some(focus.clone());
                area = area
                    .track_focus(&focus)
                    .role(gpui::Role::Region)
                    .aria_label(name)
                    .aria_keyshortcuts("ArrowUp ArrowDown PageUp PageDown Home End")
                    .on_key_down(text_region_keys(focus, handle.clone(), region.enclosing));
            }
        }
        // An area that takes focus itself (a text region, a page the view
        // focuses) shows the kit ring outside its edge while it holds
        // keyboard focus, as every control does, never a fill. It is its own
        // reveal target, dilated by the ring, so every area around it makes
        // room for the ring.
        let mut child = match &self.focus {
            Some(focus) => super::focus_ring(focus, area).into_any_element(),
            None => area.into_any_element(),
        };
        (child.request_layout(window, cx), Some(child))
    }

    fn prepaint(
        &mut self,
        id: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        child: &mut Option<AnyElement>,
        window: &mut Window,
        cx: &mut App,
    ) {
        let scroll = Scroll::Div(self.handle.clone().expect("laid out"));
        if let Some(region) = &self.region {
            *region.enclosing.borrow_mut() =
                ENCLOSING.with_borrow(|stack| stack.iter().rev().cloned().collect());
        }
        let area = Area {
            name: &self.id,
            scroll: &scroll,
            own: self.focus.as_ref().map(|focus| (focus, bounds)),
            clips: self.scrolls,
            item: None,
        };
        prepaint_scope(
            id.expect("a scroll area has an ID"),
            area,
            child.as_mut().expect("laid out"),
            window,
            cx,
        );
    }

    fn paint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        _: Bounds<Pixels>,
        child: &mut Option<AnyElement>,
        _: &mut (),
        window: &mut Window,
        cx: &mut App,
    ) {
        if self.scrolls {
            hold_wheel(Scroll::Div(self.handle.clone().expect("laid out")), window);
        }
        if let Some(child) = child {
            child.paint(window, cx);
        }
        #[cfg(test)]
        trace::painted(window.window_handle().window_id());
    }
}

impl Element for FocusScroll {
    type RequestLayoutState = ();
    type PrepaintState = ();

    fn id(&self) -> Option<ElementId> {
        match &self.kind {
            Kind::Target { .. } => None,
            Kind::Scope(id, _) => Some(id.clone()),
        }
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
        (self.child.request_layout(window, cx), ())
    }

    fn prepaint(
        &mut self,
        id: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _: &mut (),
        window: &mut Window,
        cx: &mut App,
    ) {
        match &self.kind {
            Kind::Target { include_context } => {
                if self.child.prepaint(window, cx).is_some() {
                    let control = bounds.dilate(RING_OUTSET);
                    #[cfg(test)]
                    trace::target(window.window_handle().window_id(), control);
                    offer_target(control, include_context.then_some(control));
                }
            }
            Kind::Scope(name, scroll) => {
                let id = id.expect("focus scope has an ID");
                let area = Area {
                    name,
                    scroll,
                    own: None,
                    clips: true,
                    item: self.item.clone(),
                };
                prepaint_scope(id, area, &mut self.child, window, cx);
            }
        }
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
        self.child.paint(window, cx);
        #[cfg(test)]
        trace::painted(window.window_handle().window_id());
    }
}

/// One reveal scope as its element prepaints it.
struct Area<'a> {
    /// The area's name in test traces.
    name: &'a ElementId,
    scroll: &'a Scroll,
    /// The area's own focus handle and bounds, when the area is a Tab stop.
    own: Option<(&'a gpui::FocusHandle, Bounds<Pixels>)>,
    /// Whether the area scrolls (and so clips) in this layout.
    clips: bool,
    /// The index of a virtual list item, and its list's Tab state.
    item: Option<(usize, Option<Rc<ListTab>>)>,
}

fn prepaint_scope(
    id: &GlobalElementId,
    area: Area,
    child: &mut AnyElement,
    window: &mut Window,
    cx: &mut App,
) {
    let Area {
        name: _name,
        scroll,
        own,
        clips,
        item,
    } = area;
    let capture = RevealScope::enter();
    let outside = window.take_autoscroll();
    let encloses = clips && !matches!(scroll, Scroll::Suspended);
    if encloses {
        ENCLOSING.with_borrow_mut(|stack| stack.push(scroll.clone()));
    }
    let focus = child.prepaint(window, cx);
    if encloses {
        ENCLOSING.with_borrow_mut(|stack| stack.pop());
    }
    let measured = capture.measured();
    let native = window.take_autoscroll();
    drop(capture);
    if let Some(outside) = outside {
        window.request_autoscroll(outside);
    }
    // An area that is itself the Tab stop is the target its own enclosing
    // areas reveal.
    let itself = own
        .filter(|(own, _)| focus.as_ref() == Some(*own))
        .map(|(_, bounds)| bounds.dilate(RING_OUTSET));
    #[cfg(test)]
    if let Some(itself) = itself {
        trace::target(window.window_handle().window_id(), itself);
    }
    let control = measured
        .control
        .or(itself)
        .or_else(|| native.map(|bounds| bounds.dilate(RING_OUTSET)));
    #[cfg(test)]
    trace::scope(
        window.window_handle().window_id(),
        _name,
        scroll,
        clips,
        focus.is_some(),
    );

    // Where the target sits in the scrolled content tells a layout change
    // (content inserted above it, a new text size) from the person scrolling.
    let placed = match scroll {
        Scroll::Div(handle) => control.map(|control| {
            let viewport = handle.bounds();
            let target = measured.target(control, viewport, native);
            let position = target.top() - viewport.top() - handle.offset().y;
            (target, position, contains_vertically(viewport, target))
        }),
        Scroll::List(_) | Scroll::Suspended => None,
    };
    let height = match scroll {
        Scroll::Div(handle) => Some(handle.bounds().size.height),
        Scroll::List(_) | Scroll::Suspended => None,
    };
    let (newly_focused, pushed_out) =
        window.with_element_state(id, |previous: Option<LastFocus>, _| {
            let previous = previous.unwrap_or_default();
            let same = previous.focus.and_then(|focus| focus.upgrade()) == focus;
            // A layout change pushed the focused control out of view: the
            // content moved (inserted above it, a new text size), or the
            // viewport changed size (a shorter window). The person's wheel
            // moves neither, so a place they scrolled to stays.
            let pushed_out = same
                && previous.visible
                && placed.is_some_and(|(_, position, visible)| {
                    !visible
                        && (previous
                            .position
                            .is_some_and(|before| (before - position).abs() > px(0.5))
                            || previous
                                .height
                                .zip(height)
                                .is_some_and(|(before, now)| (before - now).abs() > px(0.5)))
                });
            let last = LastFocus {
                focus: focus.as_ref().map(gpui::FocusHandle::downgrade),
                position: placed.map(|(_, position, _)| position),
                visible: placed.is_some_and(|(_, _, visible)| visible),
                height,
            };
            ((!same, pushed_out), last)
        });

    match scroll {
        Scroll::Div(handle) => {
            if let Some((target, _, _)) = placed {
                let shown = if !clips || itself.is_some() {
                    // An area that does not scroll in this layout neither
                    // moves nor clips; the areas around it reveal the target.
                    // So does an area that is itself the Tab stop: its ring
                    // is outside its own viewport, so the areas around it
                    // reveal the whole ring.
                    target
                } else if newly_focused || pushed_out {
                    reveal(handle, target, focus, window, cx)
                } else {
                    target.intersect(&handle.bounds())
                };
                // An area squeezed shut still tells the areas around it
                // where its target is, so they can bring it into view.
                offer_target(if shown.is_empty() { target } else { shown }, None);
            }
        }
        Scroll::List(list) => {
            if newly_focused
                && !list_tab::owner_moved()
                && let Some(control) = control
            {
                // The list holds its layout state mutably while
                // prepainting this item. Read it after layout.
                let list = list.clone();
                window.defer(cx, move |window, cx| {
                    if window.focused(cx) != focus {
                        return;
                    }
                    // GPUI draws a focused item that is out of view after
                    // the visible ones, not where it is: unless the item is
                    // known to be in view, move the list to the item itself.
                    let moved = match &item {
                        Some((ix, _)) => {
                            let above = list.item_is_above_viewport(*ix);
                            let below = list.item_is_below_viewport(*ix);
                            if above.is_none() || below.is_none() {
                                // Not measured yet: GPUI's reveal counts
                                // such rows as empty; put it at the top.
                                list.scroll_to(gpui::ListOffset {
                                    item_ix: *ix,
                                    offset_in_item: Pixels::ZERO,
                                });
                                true
                            } else if above == Some(true) || below == Some(true) {
                                list.scroll_to_reveal_item(*ix);
                                true
                            } else {
                                false
                            }
                        }
                        None => false,
                    };
                    let moved = moved || {
                        let viewport = list.viewport_bounds();
                        let target = measured.target(control, viewport, native);
                        let delta = reveal_delta(viewport, target);
                        if delta != Pixels::ZERO {
                            list.scroll_by(-delta);
                        }
                        delta != Pixels::ZERO
                    };
                    if moved {
                        // A reveal is not the view's or the person's move.
                        if let Some((_, Some(tab))) = &item {
                            tab.revealed(&list);
                        }
                        #[cfg(test)]
                        trace::mark_moved();
                        window.refresh();
                    }
                });
            }
            // A page that scrolls around the list brings its target into
            // view too: a control in a row of a list on a page that scrolls
            // (the Actions page at Largest in a short window, round 16).
            // The list's state is held while it prepaints, so the control
            // is offered as laid out; the list's own reveal lands it next
            // frame. A list inside another list's item leaves it to that
            // list, which reveals its item.
            let in_page =
                ENCLOSING.with_borrow(|stack| matches!(stack.last(), Some(Scroll::Div(_))));
            if in_page && let Some(control) = control {
                offer_target(control, None);
            }
        }
        Scroll::Suspended => {}
    }
}

fn contains_vertically(viewport: Bounds<Pixels>, target: Bounds<Pixels>) -> bool {
    target.top() >= viewport.top() - px(0.5) && target.bottom() <= viewport.bottom() + px(0.5)
}

// The scroll origin and target are both in window coordinates. Change the
// offset after prepaint, then let the next frame lay out the revealed target.
fn reveal(
    scroll: &ScrollHandle,
    mut target: Bounds<Pixels>,
    focus: Option<gpui::FocusHandle>,
    window: &mut Window,
    cx: &mut App,
) -> Bounds<Pixels> {
    let viewport = scroll.bounds();
    let mut offset = scroll.offset();
    let previous_y = offset.y;
    let delta = reveal_delta(viewport, target);
    offset.y = (offset.y + delta).clamp(-scroll.max_offset().y, Pixels::ZERO);
    if offset.y != previous_y {
        target.origin.y += offset.y - previous_y;
        let scroll = scroll.clone();
        window.defer(cx, move |window, cx| {
            if window.focused(cx) == focus {
                scroll.set_offset(offset);
                #[cfg(test)]
                trace::mark_moved();
                window.refresh();
            }
        });
    }
    // A containing scroll area only needs to reveal the part we can show.
    target.intersect(&viewport)
}

/// How far to move the content so `target` shows, least movement first.
pub(super) fn reveal_delta(viewport: Bounds<Pixels>, target: Bounds<Pixels>) -> Pixels {
    if target.size.height > viewport.size.height {
        // Even a single control can be taller than a short viewport. Keep
        // its visible part; bring its near edge into view from either side.
        if target.top() >= viewport.bottom() {
            viewport.top() - target.top()
        } else if target.bottom() <= viewport.top() {
            viewport.bottom() - target.bottom()
        } else {
            Pixels::ZERO
        }
    } else if target.top() < viewport.top() {
        viewport.top() - target.top()
    } else {
        (viewport.bottom() - target.bottom()).min(Pixels::ZERO)
    }
}

/// What the last frame's reveal pass saw, for the Tab-through harness.
#[cfg(test)]
pub(crate) mod trace {
    use std::cell::RefCell;

    use gpui::{Bounds, ElementId, Pixels, px};

    use super::Scroll;

    /// A scroll area that contained the focus in the traced frame.
    #[derive(Clone)]
    pub(crate) struct Visit {
        pub name: String,
        scroll: Scroll,
        /// Whether the area clips its content (an area that scrolls only in
        /// some layouts does not clip in the others).
        pub clips: bool,
    }

    impl Visit {
        /// The area's visible bounds after the frame.
        pub(crate) fn viewport(&self) -> Option<Bounds<Pixels>> {
            match &self.scroll {
                Scroll::Div(handle) => Some(handle.bounds()),
                Scroll::List(list) => Some(list.viewport_bounds()),
                Scroll::Suspended => None,
            }
        }
    }

    #[derive(Clone, Copy, Default, PartialEq, Eq)]
    enum DrawPhase {
        #[default]
        Idle,
        Prepaint,
        Painted,
    }

    /// Visits and the target in the order their prepaint finished: an
    /// element inside an area finishes before the area.
    #[derive(Default)]
    struct Trace {
        visits: Vec<(usize, Visit)>,
        target: Option<(usize, Bounds<Pixels>)>,
        next: usize,
        rendered: std::collections::BTreeMap<String, Scroll>,
        window: Option<gpui::WindowId>,
        phase: DrawPhase,
        frames: usize,
        multi_frame: bool,
        pending: bool,
    }

    impl Trace {
        fn note_prepaint(&mut self, window: gpui::WindowId) {
            match self.phase {
                DrawPhase::Idle => {
                    self.phase = DrawPhase::Prepaint;
                    self.window = Some(window);
                    self.frames += 1;
                }
                DrawPhase::Prepaint => {
                    if self.window != Some(window) {
                        self.window = Some(window);
                        self.frames += 1;
                        self.multi_frame = true;
                    }
                }
                DrawPhase::Painted => {
                    self.phase = DrawPhase::Prepaint;
                    self.window = Some(window);
                    self.frames += 1;
                    self.multi_frame = true;
                }
            }
        }
    }

    thread_local! {
        static TRACE: RefCell<Trace> = RefCell::default();
    }

    pub(super) fn scope(
        window: gpui::WindowId,
        name: &ElementId,
        scroll: &Scroll,
        clips: bool,
        focused: bool,
    ) {
        TRACE.with_borrow_mut(|trace| {
            trace.note_prepaint(window);
            if trace
                .rendered
                .insert(name.to_string(), scroll.clone())
                .is_some()
            {
                trace.multi_frame = true;
            }
            if !focused {
                return;
            }
            let at = trace.next;
            trace.next += 1;
            trace.visits.push((
                at,
                Visit {
                    name: name.to_string(),
                    scroll: scroll.clone(),
                    clips,
                },
            ));
        });
    }

    pub(super) fn target(window: gpui::WindowId, bounds: Bounds<Pixels>) {
        TRACE.with_borrow_mut(|trace| {
            trace.note_prepaint(window);
            if trace.target.is_none() {
                trace.target = Some((trace.next, bounds));
                trace.next += 1;
            }
        });
    }

    pub(super) fn painted(window: gpui::WindowId) {
        TRACE.with_borrow_mut(|trace| {
            if trace.phase == DrawPhase::Prepaint && trace.window == Some(window) {
                trace.phase = DrawPhase::Painted;
            }
        });
    }

    /// Every scroll area the traced frame drew, focused or not.
    pub(crate) fn rendered() -> std::collections::BTreeSet<String> {
        TRACE.with_borrow(|trace| trace.rendered.keys().cloned().collect())
    }

    /// Where a drawn scroll area (or an item of the list it names) is
    /// scrolled to, and how far it can scroll.
    pub(crate) fn position(name: impl Fn(&str) -> bool) -> Option<Position> {
        TRACE.with_borrow(|trace| {
            let scroll = trace
                .rendered
                .iter()
                .find(|(drawn, _)| name(drawn))
                .map(|(_, scroll)| scroll.clone())?;
            Some(match scroll {
                Scroll::Div(handle) => {
                    // The first and last children, fully in view, or the
                    // offset at its limit.
                    let viewport = handle.bounds();
                    let offset = handle.offset().y;
                    let count = (0..)
                        .take_while(|ix| handle.bounds_for_item(*ix).is_some())
                        .count();
                    let shown = |ix: usize| {
                        handle.bounds_for_item(ix).map(|child| {
                            (
                                child.top() + offset >= viewport.top() - px(0.5),
                                child.bottom() + offset <= viewport.bottom() + px(0.5),
                            )
                        })
                    };
                    let max = handle.max_offset().y;
                    Position {
                        overflows: max > px(0.5),
                        at_start: offset > -px(0.5) || shown(0).is_some_and(|(top, _)| top),
                        at_end: offset < -max + px(0.5)
                            || count
                                .checked_sub(1)
                                .and_then(shown)
                                .is_some_and(|(_, bottom)| bottom),
                        offset,
                        detail: format!("offset {offset:?} of {max:?}, {count} children"),
                    }
                }
                Scroll::List(list) => {
                    let count = list.item_count();
                    let viewport = list.viewport_bounds();
                    let first = list.bounds_for_item(0);
                    let last = count
                        .checked_sub(1)
                        .and_then(|last| list.bounds_for_item(last));
                    let at_start =
                        first.is_some_and(|first| first.top() >= viewport.top() - px(0.5));
                    // The last item in full, or one taller than the
                    // viewport filling it from its top.
                    let at_end = last.is_some_and(|last| {
                        last.bottom() <= viewport.bottom() + px(0.5)
                            || last.size.height > viewport.size.height
                                && last.top() >= viewport.top() - px(0.5)
                                && last.top() <= viewport.top() + px(0.5)
                    });
                    let top = list.logical_scroll_top();
                    Position {
                        overflows: !(at_start && at_end),
                        at_start,
                        at_end,
                        offset: -(px(top.item_ix as f32 * 1000.) + top.offset_in_item),
                        detail: format!(
                            "top {top:?} of {count} items, last {last:?} in {viewport:?}"
                        ),
                    }
                }
                Scroll::Suspended => return None,
            })
        })
    }

    /// See [`position`].
    #[derive(Clone, Debug)]
    pub(crate) struct Position {
        pub overflows: bool,
        pub at_start: bool,
        pub at_end: bool,
        /// Grows more negative as the area scrolls down.
        pub offset: Pixels,
        pub detail: String,
    }

    pub(crate) fn clear() {
        TRACE.with_borrow_mut(|trace| *trace = Trace::default());
    }

    /// Whether the trace has accumulated more than one frame (so one clean
    /// draw is needed for `trace::read` to reflect only the final frame).
    pub(crate) fn needs_redraw() -> bool {
        TRACE.with_borrow(|trace| trace.multi_frame || trace.frames > 1)
    }

    /// How many distinct draw frames have been traced since the last [`clear`].
    pub(crate) fn frame_count() -> usize {
        TRACE.with_borrow(|trace| trace.frames)
    }

    /// Record that a deferred scroll/reveal requested another frame.
    pub(super) fn mark_moved() {
        TRACE.with_borrow_mut(|trace| trace.multi_frame = true);
    }

    /// Record that a virtual-list Tab entry still needs a display frame.
    pub(crate) fn mark_pending() {
        TRACE.with_borrow_mut(|trace| {
            trace.pending = true;
            trace.multi_frame = true;
        });
    }

    pub(crate) fn has_pending() -> bool {
        TRACE.with_borrow(|trace| trace.pending)
    }

    pub(crate) fn has_frame() -> bool {
        TRACE.with_borrow(|trace| trace.frames > 0 && !trace.rendered.is_empty())
    }

    /// The scroll areas around the focus, innermost first; the bounds of
    /// the innermost reveal target around it (ring included); and whether
    /// that target is inside the innermost area rather than around it.
    pub(crate) fn read() -> (Vec<Visit>, Option<Bounds<Pixels>>, bool) {
        TRACE.with_borrow(|trace| {
            let inside = match (trace.target, trace.visits.first()) {
                (Some((target, _)), Some((area, _))) => target < *area,
                _ => true,
            };
            (
                trace
                    .visits
                    .iter()
                    .map(|(_, visit)| visit.clone())
                    .collect(),
                trace.target.map(|(_, bounds)| bounds),
                inside,
            )
        })
    }
}

#[cfg(test)]
mod tests {
    use gpui::{Bounds, point, px, size};

    use super::reveal_delta;

    fn rect(top: f32, height: f32) -> Bounds<gpui::Pixels> {
        Bounds::new(point(px(0.), px(top)), size(px(10.), px(height)))
    }

    #[test]
    fn a_target_taller_than_its_viewport_shows_its_near_edge_from_either_side() {
        let viewport = rect(100., 200.);
        // Wholly below: its top comes to the viewport's top.
        assert_eq!(reveal_delta(viewport, rect(500., 400.)), px(-400.));
        // Wholly above (Shift+Tab): its bottom comes to the viewport's
        // bottom, so the end nearest the person shows. Before round 13 the
        // bottom stopped at the viewport's top and nothing showed.
        let above = rect(-600., 400.);
        let delta = reveal_delta(viewport, above);
        assert_eq!(delta, px(500.));
        let mut shown = above;
        shown.origin.y += delta;
        assert!(shown.intersects(&viewport));
        assert_eq!(shown.bottom(), viewport.bottom());
        // Partly visible: it stays.
        assert_eq!(reveal_delta(viewport, rect(250., 400.)), px(0.));
    }

    #[test]
    fn a_target_that_fits_moves_the_least() {
        let viewport = rect(100., 200.);
        assert_eq!(reveal_delta(viewport, rect(120., 50.)), px(0.));
        assert_eq!(reveal_delta(viewport, rect(80., 50.)), px(20.));
        assert_eq!(reveal_delta(viewport, rect(280., 50.)), px(-30.));
    }

    #[gpui::test]
    fn trace_flags_two_draws_with_disjoint_scroll_areas_as_multi_frame(
        cx: &mut gpui::TestAppContext,
    ) {
        use gpui::{ElementId, VisualContext as _, WindowId};

        let first_window: WindowId = cx.add_empty_window().window_handle().window_id();
        let second_window: WindowId = cx.add_empty_window().window_handle().window_id();

        // Single draw with two disjoint scroll areas: one clean frame.
        super::trace::clear();
        super::trace::scope(
            first_window,
            &ElementId::from("region-a"),
            &super::Scroll::Suspended,
            true,
            true,
        );
        super::trace::scope(
            first_window,
            &ElementId::from("region-b"),
            &super::Scroll::Suspended,
            true,
            false,
        );
        super::trace::painted(first_window);
        assert!(super::trace::has_frame());
        assert_eq!(super::trace::frame_count(), 1);
        assert!(!super::trace::needs_redraw());

        // Second draw on the same window with a completely disjoint scroll area:
        // must NOT look like a single clean frame.
        super::trace::scope(
            first_window,
            &ElementId::from("region-c"),
            &super::Scroll::Suspended,
            true,
            true,
        );
        super::trace::painted(first_window);
        assert_eq!(super::trace::frame_count(), 2);
        assert!(super::trace::needs_redraw());

        // Two different windows prepainting without clearing also count as multi-frame.
        super::trace::clear();
        super::trace::scope(
            first_window,
            &ElementId::from("region-a"),
            &super::Scroll::Suspended,
            true,
            true,
        );
        super::trace::scope(
            second_window,
            &ElementId::from("region-b"),
            &super::Scroll::Suspended,
            true,
            true,
        );
        assert_eq!(super::trace::frame_count(), 2);
        assert!(super::trace::needs_redraw());
    }
}
