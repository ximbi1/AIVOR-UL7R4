"""A clickable GTK window for Drive 1.1b's in-process XTest click/move tests.

Distinct from x11_fixture.py (Vision 1-3's read-only capture fixture): this window's
button actually reacts to a click — its label changes and it prints one JSON line per
click to stdout — so a test can verify a REAL application state change resulted from the
injected XTest event, not merely that the request was accepted.
"""

import json
import sys
import gi

gi.require_version("Gtk", "3.0")
gi.require_version("Gdk", "3.0")
gi.require_version("GdkX11", "3.0")
from gi.repository import Gdk, GdkX11, GLib, Gtk  # noqa: F401

width, height = map(int, sys.argv[1:3])
win = Gtk.Window(title="Ultra Click Target")
win.set_default_size(width, height)
win.move(20, 20)
box = Gtk.Box(orientation=Gtk.Orientation.VERTICAL, spacing=8, margin=12)
button = Gtk.Button(label="Click me")
clicks = {"count": 0}


def on_clicked(_widget):
    clicks["count"] += 1
    button.set_label(f"Clicked {clicks['count']}")
    print(json.dumps({"clicked": clicks["count"]}), flush=True)


button.connect("clicked", on_clicked)
box.pack_start(button, False, False, 0)
win.add(box)
win.show_all()


def announce():
    print(json.dumps({"window": win.get_window().get_xid()}), flush=True)
    return False


def repaint():
    win.queue_draw()
    return True


GLib.timeout_add(200, announce)
GLib.timeout_add(120, repaint)
Gtk.main()
