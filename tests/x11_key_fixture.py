"""A focused GTK window for Drive 1.2a's in-process key-combo actuation tests.

Mirrors x11_click_fixture.py's convention (announces its window XID once mapped,
prints one JSON line per observed event) but reacts to a real keyboard combination
(Ctrl+K) instead of a click, via a direct `key-press-event` handler — so a test can
verify a REAL application state change resulted from the injected XTest key events,
not merely that the request was accepted.
"""

import json
import sys
import gi

gi.require_version("Gtk", "3.0")
gi.require_version("Gdk", "3.0")
gi.require_version("GdkX11", "3.0")
from gi.repository import Gdk, GdkX11, GLib, Gtk  # noqa: F401

width, height = map(int, sys.argv[1:3])
win = Gtk.Window(title="Ultra Key Target")
win.set_default_size(width, height)
win.move(20, 20)
entry = Gtk.Entry()
win.add(entry)
win.show_all()
entry.grab_focus()

combos = {"count": 0}


def on_key_press(_widget, event):
    ctrl = bool(event.state & Gdk.ModifierType.CONTROL_MASK)
    if ctrl and event.keyval == Gdk.KEY_k:
        combos["count"] += 1
        print(json.dumps({"combo": combos["count"]}), flush=True)
    return False


win.connect("key-press-event", on_key_press)


def announce():
    print(json.dumps({"window": win.get_window().get_xid()}), flush=True)
    return False


def repaint():
    win.queue_draw()
    return True


GLib.timeout_add(200, announce)
GLib.timeout_add(120, repaint)
Gtk.main()
