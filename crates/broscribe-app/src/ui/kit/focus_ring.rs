//! The kit focus ring: while an element holds keyboard focus, a ring in the
//! theme's focus colour [`RING_OUTSET`] outside its edge. Never a fill: a
//! fill is the selection treatment (a selected row, a chosen option), and a
//! focused heading, list or text region filled with the focus colour reads as
//! selected.
//!
//! The ring is painted, not styled. A GPUI box shadow, the only style that
//! reaches outside an element, is painted under the whole element: on an
//! element with no opaque fill of its own (a title, a list, a text region, a
//! ghost control) the shadow showed through as a violet fill. So
//! [`super::focus_halo`] only tints the element's own border, and the ring
//! comes from [`focus_ring`] (an element whose handle the view holds) or
//! [`control_focus_ring`] (a control that keeps its own handle): both paint
//! two border-only quads after the element, a solid edge and a band outside
//! it, as gpui-component's own controls draw their ring.

use gpui::component::ActiveTheme as _;
use gpui::{
    AbsoluteLength, AnyElement, App, Bounds, Corners, Edges, Element, ElementId, FocusHandle,
    GlobalElementId, Hsla, InspectorElementId, IntoElement, LayoutId, Pixels, Window, px,
};

use super::RING_OUTSET;

/// The solid edge's width; the band outside it is [`RING_OUTSET`] wide.
const EDGE: Pixels = px(1.);

/// The band's opacity, as gpui-component's controls draw theirs.
const BAND_OPACITY: f32 = 0.5;

enum Holder {
    /// The view's handle: the ring shows while that handle is focused (not
    /// while a control inside the element is).
    Handle(FocusHandle),
    /// A control that keeps its own handle: the ring shows while focus is on
    /// anything inside the wrapper, which for a control is the control.
    Within(Option<FocusHandle>),
}

/// Ring `child` while `focus` holds keyboard focus. For an element that
/// tracks `focus` itself: a heading, a list box, a scroll region, a row.
pub(crate) fn focus_ring(focus: &FocusHandle, child: impl IntoElement) -> FocusRing {
    FocusRing {
        holder: Holder::Handle(focus.clone()),
        child: child.into_any_element(),
        radius: None,
        colour: None,
    }
}

/// Ring a control that keeps its own focus handle (a toolkit tab, a button,
/// a link that is a Tab stop by its index) while it holds keyboard focus.
/// Only for a control with no focusable content of its own.
pub(crate) fn control_focus_ring(child: impl IntoElement) -> FocusRing {
    FocusRing {
        holder: Holder::Within(None),
        child: child.into_any_element(),
        radius: None,
        colour: None,
    }
}

/// See [`focus_ring`]. Lays its child out unchanged and adds no Tab stop.
pub struct FocusRing {
    holder: Holder,
    child: AnyElement,
    radius: Option<AbsoluteLength>,
    colour: Option<Hsla>,
}

impl FocusRing {
    /// The element's corner radius: the ring follows it.
    pub(crate) fn rounded(mut self, radius: impl Into<AbsoluteLength>) -> Self {
        self.radius = Some(radius.into());
        self
    }

    /// A pill or a circle: the ring follows its round ends.
    pub(crate) fn rounded_full(mut self) -> Self {
        self.radius = Some(AbsoluteLength::Pixels(Pixels::MAX));
        self
    }

    /// A ring colour other than the theme's (the visor's own accent).
    pub(crate) fn colour(mut self, colour: Hsla) -> Self {
        self.colour = Some(colour);
        self
    }

    fn holds_focus(&self, window: &Window, cx: &App) -> bool {
        match &self.holder {
            Holder::Handle(focus) => focus.is_focused(window),
            Holder::Within(container) => window.focused(cx).is_some_and(|focused| {
                container
                    .as_ref()
                    .is_some_and(|container| container.contains(&focused, window))
            }),
        }
    }
}

/// The quads that draw the ring around `bounds`: a solid edge on the
/// element's own edge and a band [`RING_OUTSET`] wide outside it. Both are
/// border-only, with a transparent background.
pub(crate) fn ring_quads(
    bounds: Bounds<Pixels>,
    radius: Pixels,
    ring: Hsla,
) -> [gpui::PaintQuad; 2] {
    // No rounder than the element's shorter side allows (a pill's ends).
    let radius = radius
        .min(bounds.size.width.min(bounds.size.height) / 2.)
        .max(Pixels::ZERO);
    let corners = |radius: Pixels| Corners::all(radius);
    [
        gpui::quad(
            bounds,
            corners(radius),
            gpui::transparent_black(),
            Edges::all(EDGE),
            ring,
            gpui::BorderStyle::Solid,
        ),
        gpui::quad(
            bounds.dilate(RING_OUTSET),
            corners(radius + RING_OUTSET),
            gpui::transparent_black(),
            Edges::all(RING_OUTSET),
            ring.opacity(BAND_OPACITY),
            gpui::BorderStyle::Solid,
        ),
    ]
}

impl IntoElement for FocusRing {
    type Element = Self;

    fn into_element(self) -> Self {
        self
    }
}

impl Element for FocusRing {
    type RequestLayoutState = ();
    type PrepaintState = ();

    fn id(&self) -> Option<ElementId> {
        None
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
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        _: Bounds<Pixels>,
        _: &mut (),
        window: &mut Window,
        cx: &mut App,
    ) {
        if let Holder::Within(container) = &mut self.holder {
            // A handle on this element's own dispatch node, which holds the
            // control's: it tells whether focus is on the control. Not a Tab
            // stop, never focused itself.
            let handle = container.get_or_insert_with(|| cx.focus_handle());
            window.set_focus_handle(handle, cx);
        }
        self.child.prepaint(window, cx);
    }

    fn paint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _: &mut (),
        _: &mut (),
        window: &mut Window,
        cx: &mut App,
    ) {
        self.child.paint(window, cx);
        if !(window.last_input_was_keyboard() && self.holds_focus(window, cx)) {
            return;
        }
        let ring = self.colour.unwrap_or(cx.theme().ring);
        let radius = self
            .radius
            .map_or(Pixels::ZERO, |radius| radius.to_pixels(window.rem_size()));
        for quad in ring_quads(bounds, radius, ring) {
            window.paint_quad(quad);
        }
    }
}
