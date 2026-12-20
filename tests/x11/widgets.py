"""Disposable GTK widgets for the Xvfb controller test. No access to user files."""
import os
import sys
import gi

assert os.environ["DISPLAY"] == os.environ["PICO_TEST_XVFB"] != ":0"
gi.require_version("Gtk", "3.0")
from gi.repository import Gtk, GLib

window = Gtk.Window()
window.set_decorated(False)
window.move(0, 0)
layout = Gtk.Fixed()
window.add(layout)
toggle = Gtk.CheckButton(label="Enable")
toggle.set_size_request(300, 100)
layout.put(toggle, 100, 100)
scroll = Gtk.ScrolledWindow()
scroll.set_size_request(500, 300)
scroll.set_policy(Gtk.PolicyType.NEVER, Gtk.PolicyType.ALWAYS)
scroll.add(Gtk.Label(label="\n".join("Row %d" % n for n in range(150))))
layout.put(scroll, 100, 300)
toggle.connect("toggled", lambda w: print("on" if w.get_active() else "off"))
toggle.connect("button-press-event", lambda w, e: print("menu") if e.button == 3 else False)
adjustment = scroll.get_vadjustment()

def check_scroll(adj):
    if adj.get_value() > 0:
        print("scrolled")
        Gtk.main_quit()

def ready():
    window.get_window().get_display().sync()
    print("ready")
    return False

adjustment.connect("value-changed", check_scroll)
window.show_all()
GLib.idle_add(ready)
GLib.timeout_add_seconds(8, lambda: sys.exit(2))
Gtk.main()
