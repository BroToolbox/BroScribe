//! AppKit includes partially clipped rows at both ends of a scrolled
//! view. Use metadata only to find the contiguous, fully visible rows.
use super::*;

fn line_at(field: &AXUIElement, index: isize) -> Option<CFRange> {
    let line = parameterized(
        field,
        "AXLineForIndex",
        &CFNumber::new_i64(index.try_into().ok()?),
    )?;
    let line = line.downcast_ref::<CFNumber>()?.as_i64()?;
    if line < 0 {
        return None;
    }
    // At a newline boundary AppKit can return the preceding line.
    for number in [line, line.checked_add(1)?] {
        let value = parameterized(field, "AXRangeForLine", &CFNumber::new_i64(number))?;
        let row = visible_range(&value)?;
        let end = row.location + row.length;
        if row.location <= index && index < end {
            return Some(row);
        }
        if end != index {
            return None;
        }
    }
    None
}

fn interior(
    viewport: AxRect,
    bounds: AxRect,
    reported: CFRange,
    mut line: impl FnMut(isize) -> Option<CFRange>,
) -> Option<CFRange> {
    if !bounded(reported)
        || reported.length == 0
        || !bounds.is_valid()
        || bounds.x < viewport.x
        || bounds.max_x() > viewport.max_x()
    {
        return None;
    }
    let mut start = reported.location;
    let mut end = start + reported.length;
    if bounds.y < viewport.y {
        let first = line(start)?;
        if !bounded(first) || first.location != start || first.length == 0 {
            return None;
        }
        start += first.length;
    }
    if bounds.max_y() > viewport.max_y() {
        let last = line(end - 1)?;
        if !bounded(last) || last.location + last.length != end || last.length == 0 {
            return None;
        }
        end = last.location;
    }
    (start < end).then(|| CFRange::new(start, end - start))
}

pub(super) fn span(
    field: &AXUIElement,
    editor: AxRect,
    viewport: AxRect,
    reported: CFRange,
) -> Option<Span> {
    let mut span = Span {
        editor,
        viewport,
        reported,
        range: reported,
        bounds: None,
    };
    if reported.length != 0 {
        let bounds = range_bounds(field, reported)?;
        if !editor.contains_rect(bounds) {
            return None;
        }
        span.range = interior(viewport, bounds, reported, |i| line_at(field, i))?;
        span.bounds = Some(if span.range == reported {
            bounds
        } else {
            range_bounds(field, span.range)?
        });
    }
    Some(span)
}

#[test]
fn only_complete_lines_between_clipped_edges_are_eligible() {
    // Measured in a synthetic AppKit scroll view with 18-point lines.
    let viewport = AxRect {
        x: 128.,
        y: 355.,
        width: 480.,
        height: 110.,
    };
    let bounds = AxRect {
        x: 133.,
        y: 348.,
        width: 470.,
        height: 126.,
    };
    let reported = CFRange::new(123, 100);
    let row = |index| match index {
        123 => Some(CFRange::new(123, 11)),
        222 => Some(CFRange::new(212, 11)),
        _ => panic!("unexpected index"),
    };
    assert_eq!(
        interior(viewport, bounds, reported, row),
        Some(CFRange::new(134, 78))
    );
    assert_eq!(
        interior(viewport, AxRect { y: 355., ..bounds }, reported, row),
        Some(CFRange::new(123, 89))
    );
    assert_eq!(
        interior(
            viewport,
            AxRect {
                height: 110.,
                ..bounds
            },
            reported,
            row
        ),
        Some(CFRange::new(134, 89))
    );
    assert_eq!(
        interior(viewport, viewport, reported, |_| panic!()),
        Some(reported)
    );
    for incorrect in [
        None,
        Some(CFRange::new(122, 11)),
        Some(CFRange::new(123, 0)),
        Some(CFRange::new(123, 100)),
        Some(CFRange::new(123, isize::MAX)),
    ] {
        assert!(interior(viewport, bounds, reported, |_| incorrect).is_none());
    }
    assert!(interior(viewport, AxRect { x: 127., ..bounds }, reported, row).is_none());
    assert!(
        interior(
            viewport,
            bounds,
            CFRange::new(123, MAX_UNITS + 1),
            |_| panic!()
        )
        .is_none()
    );
}
