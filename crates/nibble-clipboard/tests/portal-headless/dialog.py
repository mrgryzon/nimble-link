#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Inspect and drive the portal consent dialog through AT-SPI (headless runs only).

  dialog.py dump                 print the accessibility tree of every application
  dialog.py click LABEL...       press push buttons / toggle switches and checks whose name matches
Only widget roles, names and states are printed. Needs gir1.2-atspi-2.0 and NIBBLE_ATSPI_ROOT (see
headless-session.sh).
"""
import sys
import time

import gi

gi.require_version("Atspi", "2.0")
from gi.repository import Atspi  # noqa: E402


def walk(node, depth=0, out=None):
    out = out if out is not None else []
    try:
        name = node.get_name()
        role = node.get_role_name()
        states = node.get_state_set()
        flags = [s.value_nick for s in states.get_states()
                 if s.value_nick in ("checked", "sensitive", "focused", "showing", "enabled", "pressed")]
        actions = node.get_n_actions() if hasattr(node, "get_n_actions") else 0
    except Exception as exc:  # the tree can change under us
        out.append((depth, f"<error {exc}>", "", [], 0, node))
        return out
    out.append((depth, name, role, flags, actions, node))
    for i in range(node.get_child_count()):
        child = node.get_child_at_index(i)
        if child is not None:
            walk(child, depth + 1, out)
    return out


def tree():
    desktop = Atspi.get_desktop(0)
    return walk(desktop)


def main():
    Atspi.init()
    cmd = sys.argv[1] if len(sys.argv) > 1 else "dump"
    items = tree()
    if cmd == "dump":
        for depth, name, role, flags, actions, _ in items:
            print(f"{'  ' * depth}{role} {name!r} {','.join(flags)} actions={actions}")
    elif cmd == "click":  # labels are pressed in order
        for label in sys.argv[2:]:
            time.sleep(0.5)
            items = tree()
            hit = [n for _, name, role, _, actions, n in items
                   if label.lower() in (name or "").lower().replace("_", "")
                   and role in ("button", "push button", "toggle button", "check box", "switch", "radio button")
                   and actions > 0]
            if not hit:
                print(f"no actionable widget matches {label!r}")
                continue
            ok = hit[0].do_action(0)
            print(f"clicked {label!r}: {ok}")
    else:
        sys.exit(__doc__)


main()
