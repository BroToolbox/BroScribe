//! Spacing, radii and minimum control heights from the design system.

use gpui::{Hsla, IntoElement, PathBuilder, Pixels, Rems, Styled as _, canvas, point, px, rems};

/// Spacing within a compact text group.
pub const SPACE_HALF: Rems = rems(0.125);
/// Spacing inside badges, chips and other compact groups.
pub const SPACE_1: Rems = rems(0.25);
/// The default gap between controls.
pub const SPACE_2: Rems = rems(0.5);
/// Horizontal button padding and row spacing.
pub const SPACE_3: Rems = rems(0.75);
/// Padding inside cards and page sections.
pub const SPACE_4: Rems = rems(1.);
/// Dialog padding and the gap between page sections.
pub const SPACE_6: Rems = rems(1.5);
/// Spacing for empty states and the setup assistant.
pub const SPACE_8: Rems = rems(2.);

/// Reserve the full overlay track beside a virtual list so rows clear the
/// thumb in its resting, hovered and dragged states.
pub const LIST_SCROLLBAR_GUTTER: Pixels = gpui::component::scroll::Scrollbar::width();

/// Radius of checkboxes and other small marks.
pub const RADIUS_SMALL: Rems = SPACE_1;
/// Radius of controls, rows and navigation items.
pub const RADIUS_CONTROL: Rems = SPACE_2;
/// Radius of dialogs, popovers and boxes inside a card.
pub const RADIUS_INSET: Rems = SPACE_3;
/// Radius of a card on the desk.
pub const RADIUS_CARD: Rems = SPACE_4;
/// Radius of the visor.
pub const RADIUS_VISOR: Rems = rems(1.75);

/// Minimum badge height.
pub const CONTROL_XS: Rems = rems(1.25);
/// Minimum compact control height.
pub const CONTROL_SM: Rems = rems(1.5);
/// Minimum default control height.
pub const CONTROL_MD: Rems = rems(2.);
/// Minimum large control height.
pub const CONTROL_LG: Rems = rems(2.75);

/// Preferred width for a single-column form inside a pane.
pub const FORM_WIDTH: Rems = rems(25.);

/// Paint the dashed perimeter shared by unconfirmed avatars, chips and
/// badges. A square is a circle and a wider element is a capsule.
pub(super) fn dashed_pill(colour: Hsla, stroke: Rems) -> impl IntoElement {
    dashed_border(colour, stroke, None)
}

/// Dashed outline for a drop target or a pill, inset within its bounds.
pub(crate) fn dashed_border(colour: Hsla, stroke: Rems, corner: Option<Rems>) -> impl IntoElement {
    canvas(
        |_, _, _| {},
        move |bounds, (), window, _| {
            let width = stroke.to_pixels(window.rem_size());
            let inset = width / 2.;
            let left = bounds.left() + inset;
            let right = bounds.right() - inset;
            let top = bounds.top() + inset;
            let bottom = bounds.bottom() - inset;
            let radius = (right - left).min(bottom - top) / 2.;
            let radius = corner.map_or(radius, |r| radius.min(r.to_pixels(window.rem_size())));
            if radius <= Pixels::ZERO {
                return;
            }
            let arc = point(radius, radius);
            let mut path = PathBuilder::stroke(width).dash_array(&[width * 2., width * 2.]);
            path.move_to(point(left + radius, top));
            path.line_to(point(right - radius, top));
            path.arc_to(arc, px(0.), false, true, point(right, top + radius));
            path.line_to(point(right, bottom - radius));
            path.arc_to(arc, px(0.), false, true, point(right - radius, bottom));
            path.line_to(point(left + radius, bottom));
            path.arc_to(arc, px(0.), false, true, point(left, bottom - radius));
            path.line_to(point(left, top + radius));
            path.arc_to(arc, px(0.), false, true, point(left + radius, top));
            path.close();
            if let Ok(path) = path.build() {
                window.paint_path(path, colour);
            }
        },
    )
    .absolute()
    .inset_0()
    .size_full()
}
