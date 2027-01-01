#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Give the headless Mutter seat a keyboard (headless runs only).

wl-copy cannot take the Wayland selection on GNOME without a keyboard-focused surface, and a
headless seat has no keyboard capability. This opens a private org.gnome.Mutter.RemoteDesktop
session, presses and releases Shift once (which creates the virtual keyboard), and stays alive
for SECONDS so the seat keeps the capability. Usage: vkbd.py [SECONDS [CLICK_AFTER]]

With CLICK_AFTER it also clicks the middle of the 1280x720 virtual monitor after that many
seconds, which focuses a freshly mapped window (the shell does not focus it on its own).
"""
import sys

import gi

gi.require_version("Gio", "2.0")
from gi.repository import Gio, GLib  # noqa: E402

seconds = int(sys.argv[1]) if len(sys.argv) > 1 else 60
bus = Gio.bus_get_sync(Gio.BusType.SESSION)
name, root = "org.gnome.Mutter.RemoteDesktop", "/org/gnome/Mutter/RemoteDesktop"
path = bus.call_sync(name, root, name, "CreateSession", None, GLib.VariantType("(o)"), 0, -1, None).unpack()[0]
sess = f"{name}.Session"
bus.call_sync(name, path, sess, "Start", None, None, 0, -1, None)
for state in (True, False):
    bus.call_sync(name, path, sess, "NotifyKeyboardKeysym", GLib.Variant("(ub)", (0xFFE1, state)), None, 0, -1, None)
print("virtual keyboard ready", flush=True)


def call(method, args):
    bus.call_sync(name, path, sess, method, args, None, 0, -1, None)


def click_middle():
    call("NotifyPointerMotionRelative", GLib.Variant("(dd)", (-5000.0, -5000.0)))
    call("NotifyPointerMotionRelative", GLib.Variant("(dd)", (640.0, 360.0)))
    for state in (True, False):
        call("NotifyPointerButton", GLib.Variant("(ib)", (272, state)))
    print("clicked", flush=True)
    return False


if len(sys.argv) > 2:
    GLib.timeout_add_seconds(int(sys.argv[2]), click_middle)
GLib.timeout_add_seconds(seconds, lambda: sys.exit(0))
GLib.MainLoop().run()
