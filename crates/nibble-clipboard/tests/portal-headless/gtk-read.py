#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Wayland-native clipboard reader for the headless portal test (a GTK4 window that reads the
clipboard once and prints its length and a verdict; never the content).
Usage: gtk-read.py EXPECTED [DELAY]   exit 0 if the clipboard text equals EXPECTED, else 1."""
import sys

import gi

gi.require_version("Gtk", "4.0")
from gi.repository import GLib, Gtk  # noqa: E402

expected = sys.argv[1]
delay = float(sys.argv[2]) if len(sys.argv) > 2 else 1.5
result = {"code": 1}


def on_activate(app):
    win = Gtk.ApplicationWindow(application=app, title="nibble-test-reader")
    win.present()

    def read():
        def done(clip, res):
            try:
                text = clip.read_text_finish(res)
            except Exception as exc:  # noqa: BLE001
                print("read failed:", type(exc).__name__, flush=True)
                app.quit()
                return
            ok = text == expected
            print("read", len(text or ""), "chars, equal:", ok, flush=True)
            result["code"] = 0 if ok else 1
            app.quit()

        win.get_clipboard().read_text_async(None, done)
        return False

    GLib.timeout_add(int(delay * 1000), read)
    GLib.timeout_add_seconds(15, app.quit)


app = Gtk.Application(application_id="io.github.mrgryzon.NibbleTestReader")
app.connect("activate", on_activate)
app.run([])
sys.exit(result["code"])
