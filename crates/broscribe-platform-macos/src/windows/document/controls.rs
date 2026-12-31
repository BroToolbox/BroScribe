//! A protected field need not have focus. Inspect the reported hierarchy
//! of the chosen window, including controls outside a future crop. This
//! can veto a choice, never establish visibility or authorize a read.

use super::*;
use Stop::Denied;
use std::ops::{Range, RangeInclusive};

// One budget for all descendants, including those waiting to be visited.
const MAX_CONTROLS: usize = 256;

struct Node {
    object: CFRetained<AXUIElement>,
    key: Element,
    parent: usize,
    children: Range<usize>,
}

impl Node {
    fn new(object: CFRetained<AXUIElement>, parent: usize) -> Self {
        Self {
            key: Element::from(object.clone()),
            object,
            parent,
            children: 0..0,
        }
    }
}

fn children(
    node: &AXUIElement,
    name: &CFString,
    allowed: RangeInclusive<usize>,
    check: &dyn Fn() -> Result<(), Stop>,
) -> Result<Vec<CFRetained<AXUIElement>>, Stop> {
    check()?;
    let mut count = 0;
    // SAFETY: count is a writable CFIndex. A leaf must report zero.
    if unsafe { node.attribute_value_count(name, NonNull::from(&mut count)) } != AXError::Success
        || !allowed.contains(&usize::try_from(count).map_err(|_| Denied)?)
    {
        return Err(Denied);
    }
    if count == 0 {
        return Ok(Vec::new());
    }
    check()?;
    let mut values = ptr::null();
    // SAFETY: valid output for a retained array. Request one spare entry
    // to detect a growing list without copying an unbounded attribute.
    if unsafe { node.copy_attribute_values(name, 0, count + 1, NonNull::from(&mut values)) }
        != AXError::Success
    {
        return Err(Denied);
    }
    let raw = NonNull::new(values.cast_mut()).ok_or(Denied)?;
    // SAFETY: AXChildren returns a +1 array of CF objects. Check each type.
    let values: CFRetained<CFArray<CFType>> =
        unsafe { CFRetained::cast_unchecked(CFRetained::from_raw(raw)) };
    if values.len() != count as usize {
        return Err(Denied);
    }
    values
        .iter()
        .map(|value| value.downcast::<AXUIElement>().map_err(|_| Denied))
        .collect()
}

pub(super) fn inspect(
    window: &CFRetained<AXUIElement>,
    pid: u32,
    focus_path: &[Element],
    text: Option<AxRect>,
    check: &dyn Fn() -> Result<(), Stop>,
) -> Result<(), Stop> {
    let name = CFString::from_str("AXChildren");
    let names = focus::control_attributes(text.is_some());
    let key = Element::from(window.clone());
    let verify = |node: &Node, parent: &Node| {
        // AppKit can omit AXWindow on a nested AXGroup under the zoom
        // button. Only off the focus path can the independently checked
        // parent chain supply that missing link. Never accept a mismatch.
        let outside = !focus_path.contains(&node.key);
        let nested = node.parent != 0 && outside;
        // AX child order cannot establish which sibling is on top.
        // Only the editor itself and its verified ancestors may overlap.
        let avoid = text.filter(|_| outside);
        let owner = focus::parent(&node.object, &key, pid, &names, check, nested, avoid)?;
        if Element::from(owner) != parent.key {
            return Err(Denied);
        }
        Ok(())
    };
    walk(window, focus_path, verify, |node, allowed| {
        children(node, &name, allowed, check)
    })
}

fn walk(
    window: &CFRetained<AXUIElement>,
    focus_path: &[Element],
    mut verify: impl FnMut(&Node, &Node) -> Result<(), Stop>,
    mut children: impl FnMut(
        &AXUIElement,
        RangeInclusive<usize>,
    ) -> Result<Vec<CFRetained<AXUIElement>>, Stop>,
) -> Result<(), Stop> {
    let mut nodes = vec![Node::new(window.clone(), 0)];
    // The sample already counts the window and every control on its
    // focus path, including descendants we have not reached yet.
    let mut remaining = (MAX_CONTROLS + 1)
        .checked_sub(focus_path.len())
        .ok_or(Denied)?;
    let mut index = 0;
    while index < nodes.len() {
        let node = &nodes[index];
        if index != 0 {
            verify(node, &nodes[node.parent])?;
        }
        // Account for exactly the expected focus child now. A pause
        // before the next visit must not hide a missing or moved control.
        let mut focused_child = focus_path
            .windows(2)
            .find(|edge| edge[1] == node.key)
            .map(|edge| &edge[0]);
        let min = usize::from(index == 0 || focused_child.is_some());
        let max = remaining + usize::from(focused_child.is_some());
        let start = nodes.len();
        for child in children(&node.object, min..=max)? {
            let child = Node::new(child, index);
            if focus_path.contains(&child.key) {
                if focused_child.take() != Some(&child.key) {
                    return Err(Denied);
                }
            } else {
                remaining = remaining.checked_sub(1).ok_or(Denied)?;
            }
            if nodes.iter().any(|other| other.key == child.key) {
                return Err(Denied);
            }
            nodes.push(child);
        }
        if focused_child.is_some() {
            return Err(Denied);
        }
        nodes[index].children = start..nodes.len();
        index += 1;
    }
    // Revisit in reverse so a late insertion into an earlier branch can
    // invalidate this sample. Compare before the next cancellation point.
    for (index, node) in nodes.iter().enumerate().rev() {
        if index != 0 {
            verify(node, &nodes[node.parent])?;
        }
        let expected = &nodes[node.children.clone()];
        let actual = children(&node.object, expected.len()..=expected.len())?;
        if actual.len() != expected.len()
            || !actual
                .into_iter()
                .zip(expected)
                .all(|(item, original)| Element::from(item) == original.key)
        {
            return Err(Denied);
        }
    }
    Ok(())
}

#[test]
fn the_unfocused_branch_is_checked_again_even_if_its_size_stays_the_same() {
    use objc2_core_foundation::CFEqual;

    // Equality tokens only. Both samples have the same focus path.
    let token = |pid| crate::ax::application(pid, AX_TIMEOUT).unwrap();
    let (window, button, group, field, other) =
        (token(101), token(102), token(103), token(104), token(105));
    let path = [Element::from(button.clone()), Element::from(window.clone())];
    let sample = |protected, replaced| {
        let mut visits = 0;
        let mut lists = 0;
        walk(
            &window,
            &path,
            |node, _| {
                if CFEqual(Some(&node.object), Some(&field)) {
                    visits += 1;
                    if visits == 2 && protected {
                        return Err(Denied);
                    }
                }
                Ok(())
            },
            |node, allowed| {
                let found = if CFEqual(Some(node), Some(&window)) {
                    vec![button.clone(), group.clone()]
                } else if CFEqual(Some(node), Some(&group)) {
                    lists += 1;
                    vec![if lists == 2 && replaced {
                        other.clone()
                    } else {
                        field.clone()
                    }]
                } else {
                    vec![]
                };
                assert!(allowed.contains(&found.len()));
                Ok(found)
            },
        )
    };
    assert!(sample(false, false).is_ok());
    assert!(matches!(sample(true, false), Err(Denied)));
    assert!(matches!(sample(false, true), Err(Denied)));
}

#[test]
fn a_pause_cannot_hide_a_focus_control_listed_under_the_wrong_parent() {
    // The focus sample found a button inside a group. The window now
    // reports both as direct children. Reject before visiting the group.
    let token = |pid| crate::ax::application(pid, AX_TIMEOUT).unwrap();
    let (window, group, button) = (token(101), token(102), token(103));
    let path = [
        Element::from(button.clone()),
        Element::from(group.clone()),
        Element::from(window.clone()),
    ];
    let result = walk(
        &window,
        &path,
        |_, _| Err(Stop::Cancelled),
        |_, allowed| {
            // Reserve one slot for the button expected inside the group.
            assert_eq!(allowed, 1..=MAX_CONTROLS - 1);
            Ok(vec![group.clone(), button.clone()])
        },
    );
    assert!(matches!(result, Err(Denied)));
}
