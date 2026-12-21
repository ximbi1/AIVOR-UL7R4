"""A test window for the private Xvfb session used by xvfb_e2e.py."""
import json
import sys
import gi

gi.require_version("Gtk", "3.0")
gi.require_version("Gdk", "3.0")
gi.require_version("GdkX11", "3.0")
from gi.repository import Gdk, GdkX11, GLib, Gtk  # noqa: F401

width, height = map(int, sys.argv[1:3])
decoy = sys.argv[3] == "decoy"
color = "#ce2222" if decoy else "#2b6fae"
provider = Gtk.CssProvider()
provider.load_from_data(f"window, box {{ background-color: {color}; }}".encode())
Gtk.StyleContext.add_provider_for_screen(
    Gdk.Screen.get_default(), provider, Gtk.STYLE_PROVIDER_PRIORITY_APPLICATION
)
win = Gtk.Window(title="Decoy" if decoy else "Ultra Calculator")
win.set_default_size(width, height)
win.move(20, 20)
if not decoy:
    box = Gtk.Box(orientation=Gtk.Orientation.VERTICAL, spacing=8, margin=12)
    box.pack_start(Gtk.Button(label="Compute total"), False, False, 0)
    password = Gtk.Entry(visibility=False)
    password.set_text("fixture-secret-should-not-leak")
    password.get_accessible().set_name("fixture-sensitive-name")
    box.pack_start(password, False, False, 0)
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
