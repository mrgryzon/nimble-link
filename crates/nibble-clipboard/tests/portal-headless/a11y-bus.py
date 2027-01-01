#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Fake org.a11y.Bus launcher for the headless session.

at-spi2-core is not installed in the dev container and its launcher hardcodes /usr paths, so this
claims org.a11y.Bus on the session bus and hands out the address of an a11y dbus-daemon that
headless-session.sh started itself. Usage: a11y-bus.py ADDRESS
"""
import signal
import sys

import gi

gi.require_version("Gio", "2.0")
from gi.repository import Gio, GLib  # noqa: E402

ADDRESS = sys.argv[1]
XML = """
<node>
  <interface name="org.a11y.Bus">
    <method name="GetAddress"><arg type="s" direction="out"/></method>
  </interface>
  <interface name="org.a11y.Status">
    <property name="IsEnabled" type="b" access="readwrite"/>
    <property name="ScreenReaderEnabled" type="b" access="readwrite"/>
  </interface>
</node>
"""


def on_call(conn, sender, path, iface, method, params, invocation):
    invocation.return_value(GLib.Variant("(s)", (ADDRESS,)))


def on_prop(conn, sender, path, iface, name):
    return GLib.Variant("b", True)


def on_bus(conn, name):
    node = Gio.DBusNodeInfo.new_for_xml(XML)
    conn.register_object("/org/a11y/bus", node.interfaces[0], on_call, None, None)
    conn.register_object("/org/a11y/bus", node.interfaces[1], None, on_prop, None)


loop = GLib.MainLoop()
signal.signal(signal.SIGTERM, lambda *_: loop.quit())
Gio.bus_own_name(Gio.BusType.SESSION, "org.a11y.Bus", Gio.BusNameOwnerFlags.NONE, on_bus, None,
                 lambda *_: sys.exit("could not own org.a11y.Bus"))
loop.run()
