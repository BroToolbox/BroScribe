"""Inspect or invoke the native AT-SPI tree of one named process."""
import argparse
import json
import re
import sys
import time

import pyatspi
from gi.repository import GLib


def walk(node, depth=0):
    if node is None:
        return
    yield node, depth
    for child in node:
        if child is not None:
            yield from walk(child, depth + 1)


def describe(node, depth):
    entry = {
        "depth": depth,
        "role": node.getRoleName(),
        "name": node.name or "",
        "description": node.description or "",
        "focused": node.getState().contains(pyatspi.STATE_FOCUSED),
    }
    try:
        entry["attributes"] = node.getAttributes()
    except (RuntimeError, NotImplementedError):
        entry["attributes"] = []
    return entry


def extents(node):
    """x, y, width and height of a node in its window."""
    box = node.queryComponent().getExtents(pyatspi.WINDOW_COORDS)
    return {"x": box.x, "y": box.y, "width": box.width, "height": box.height}


def matching_nodes(pid):
    for app in pyatspi.Registry.getDesktop(0):
        if app is not None and app.get_process_id() == pid:
            yield from walk(app)


def activate(node):
    try:
        actions = node.queryAction()
    except NotImplementedError:
        return False
    for index in range(actions.nActions):
        if actions.getName(index).lower() in {"click", "press", "activate"}:
            # Delivery is uncertain even if the target vanishes mid-call.
            # Only the lookup may be retried, never the action itself.
            try:
                if not actions.doAction(index):
                    sys.exit("click: action failed")
            except GLib.Error as error:
                sys.exit(f"click: {error}")
            return True
    return False


parser = argparse.ArgumentParser(description=__doc__)
parser.add_argument("pid", type=int)
parser.add_argument("action", choices=["dump", "focus", "find", "click", "locate"])
parser.add_argument("name", nargs="?", default="")
parser.add_argument("--role")
parser.add_argument("--contains", action="store_true", help="match the name anywhere, not only at its start")
parser.add_argument("--occurrence", type=int, default=1)
parser.add_argument("--timeout", type=float, default=7)
args = parser.parse_args()
deadline = time.monotonic() + args.timeout
while True:
    try:
        nodes = list(matching_nodes(args.pid))
        if args.action == "dump" and nodes:
            print(json.dumps([describe(node, depth) for node, depth in nodes], indent=2))
            break
        occurrence = 0
        for node, depth in nodes:
            if args.role and args.role != node.getRoleName():
                continue
            if args.action == "focus" and not node.getState().contains(pyatspi.STATE_FOCUSED):
                continue
            name = node.name or ""
            if args.action in ("find", "click", "locate") and not (
                args.name in name if args.contains else name.startswith(args.name)
            ):
                continue
            occurrence += 1
            if occurrence != args.occurrence:
                continue
            entry = describe(node, depth)
            if args.action == "click" and not activate(node):
                continue
            if args.action == "locate":
                entry.update(extents(node))
            print(json.dumps(entry))
            sys.exit(0)
    except GLib.Error as error:
        # A redraw can retire a node between walking the tree and reading it.
        # Some AT-SPI lookups report just the retired object's path. Retry
        # those reads within the same deadline, never replay a click.
        message = str(error)
        stale_path = re.fullmatch(
            r"atspi_error: /org/a11y/atspi/accessible/\d+/\d+ \(1\)", message
        )
        if not stale_path and "Unknown object" not in message and "The application no longer exists" not in message:
            raise
    if time.monotonic() >= deadline:
        sys.exit(f"{args.action}: no matching node for PID {args.pid} ({args.name!r})")
    time.sleep(0.15)
