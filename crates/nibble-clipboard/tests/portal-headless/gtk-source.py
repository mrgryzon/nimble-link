#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Wayland-native clipboard source for headless runs.

wl-copy needs a keyboard-focused surface on GNOME (no data-control), which a headless shell does
not give a bare wl-clipboard process. A GTK4 window does get focus. Usage:
  gtk-source.py TEXT [SECONDS [DELAY]]  put TEXT on the clipboard DELAY s (default 1.5) after the window
                          appeared, then stay SECONDS
"""
import sys

import gi

gi.require_version("Gtk", "4.0")
from gi.repository import GLib, Gtk  # noqa: E402

text = sys.argv[1]
seconds = int(sys.argv[2]) if len(sys.argv) > 2 else 10
delay = float(sys.argv[3]) if len(sys.argv) > 3 else 1.5


def on_activate(app):
    win = Gtk.ApplicationWindow(application=app, title="nibble-test-source")
    win.present()

    def set_clip():
        win.get_clipboard().set(text)
        print("clipboard set, focus =", win.is_active(), flush=True)
        return False

    GLib.timeout_add(int(delay * 1000), set_clip)
    GLib.timeout_add_seconds(seconds, app.quit)


app = Gtk.Application(application_id="io.github.mrgryzon.NibbleS1Source")
app.connect("activate", on_activate)
app.run([])
