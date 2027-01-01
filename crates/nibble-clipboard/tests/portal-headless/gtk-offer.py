#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Clipboard owner for the headless portal tests: offers TEXT as exactly the given MIME types, and
2 s later clears the clipboard or exits. Never prints the text.
Usage: gtk-offer.py TEXT DELAY clear|exit MIME...
With GDK_BACKEND=x11 a DELAY of 1 s is enough; a Wayland window needs the focus from vkbd.py first."""
import sys

import gi

gi.require_version("Gdk", "4.0")
gi.require_version("Gtk", "4.0")
from gi.repository import Gdk, GLib, Gtk  # noqa: E402

text, delay, end, mimes = sys.argv[1], int(sys.argv[2]), sys.argv[3], sys.argv[4:]


def on_activate(app):
    win = Gtk.ApplicationWindow(application=app, title="nibble-test-offer")
    win.present()
    clip = win.get_clipboard()

    def offer():
        data = GLib.Bytes.new(text.encode())
        parts = [Gdk.ContentProvider.new_for_bytes(m, data) for m in mimes]
        clip.set_content(Gdk.ContentProvider.new_union(parts))
        return False

    def finish():
        if end == "clear":
            clip.set_content(None)
            GLib.timeout_add_seconds(3, app.quit)
        else:
            app.quit()
        return False

    GLib.timeout_add_seconds(delay, offer)
    GLib.timeout_add_seconds(delay + 2, finish)


app = Gtk.Application(application_id="io.github.mrgryzon.NibbleTestOffer")
app.connect("activate", on_activate)
app.run([])
