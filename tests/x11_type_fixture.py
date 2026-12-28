"""A focused GTK window for Drive 1.2b's in-process text-typing actuation tests.

Mirrors x11_key_fixture.py's convention (announces its window XID once mapped, prints
one JSON line per observed event) but observes the actual CONTENT of a real `Gtk.Entry`
after each change, rather than a boolean/counter signal — so a test can verify the
EXACT characters that landed in a real application, not merely that a request was
accepted or that some key fired.
"""

import json
import sys
import gi

gi.require_version("Gtk", "3.0")
gi.require_version("Gdk", "3.0")
gi.require_version("GdkX11", "3.0")
from gi.repository import Gdk, GdkX11, GLib, Gtk  # noqa: F401

width, height = map(int, sys.argv[1:3])
win = Gtk.Window(title="Ultra Type Target")
win.set_default_size(width, height)
win.move(20, 20)
entry = Gtk.Entry()
win.add(entry)
win.show_all()
entry.grab_focus()


def on_changed(widget):
    print(json.dumps({"text": widget.get_text()}), flush=True)


entry.connect("changed", on_changed)


def announce():
    print(json.dumps({"window": win.get_window().get_xid()}), flush=True)
    return False


def repaint():
    win.queue_draw()
    return True


GLib.timeout_add(200, announce)
GLib.timeout_add(120, repaint)
Gtk.main()
