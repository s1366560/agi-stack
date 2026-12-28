"""Real GTK events and rendering on a private Xvfb and private AT-SPI registry."""

import json
import os
from pathlib import Path
import re
import secrets
import subprocess
import sys
from tempfile import TemporaryDirectory
import time
import unittest
from unittest.mock import Mock

from window_input import Capture, Failure, WindowInput
from x11 import Window


class TestInputs(unittest.TestCase):
    def setUp(self):
        self.api = Mock()
        self.api.protected.return_value = []
        self.frame = Window(10, 20, 3, 5, 2048, 1200)
        self.transport = Mock()
        self.transport.resolve.return_value = self.frame
        self.transport.geometry.return_value = self.frame
        self.transport.keycode.return_value = 50
        self.transport.show.return_value = True
        self.inputs = WindowInput(self.transport)
        self.mapping = Capture(self.frame, (1024, 600), time.monotonic())
        self.inputs.maps["win"] = self.mapping

    def dispatch(self, method, **kwargs):
        options = {"windowId": "win", "appHandle": "app", **kwargs}
        return self.inputs.dispatch(self.api, Mock(pid=20), ("node", "title"), method, options)

    def test_reject_expired_moved_or_unrelated_windows(self):
        with self.assertRaisesRegex(Failure, "screenshot_required"):
            self.dispatch("click", x=0, y=0, windowId="other")
        self.mapping.created -= 31
        with self.assertRaisesRegex(Failure, "screenshot_required"):
            self.dispatch("click", x=0, y=0)
        self.inputs.maps["win"] = Capture(self.frame, (1024, 600), time.monotonic())
        self.transport.resolve.return_value = Window(10, 20, 4, 5, 2048, 1200)
        with self.assertRaisesRegex(Failure, "screenshot_required"):
            self.dispatch("click", x=1, y=1)
        self.transport.send.assert_not_called()

    def test_hold_release_across_handles_and_after_cancellation(self):
        moved = self.dispatch("mouseMove", x=999, y=999, relative=True)
        self.assertEqual(moved["virtualCursor"], dict(x=1023, y=599, width=1024, height=600))
        self.assertFalse(moved["systemPointerMoved"])
        self.dispatch("toggleMouse", mouseButton="middle", direction="down")
        self.transport.send.assert_called_with(self.frame, (2047, 1199), 4, 2, 0)
        self.assertEqual(self.inputs.held_rows(), [
            dict(kind="mouse", code="middle", appHandle="app", windowId="win")
        ])
        with self.assertRaisesRegex(Failure, "invalid_window"):
            self.dispatch("toggleMouse", mouseButton="middle", direction="up", windowId="other")
        self.dispatch("toggleMouse", mouseButton="middle", direction="up", appHandle="new")
        self.assertFalse(self.inputs.held_rows())
        self.assertFalse(self.inputs.maps)
        self.dispatch("sendKeyEvent", key="Shift", direction="down")
        self.assertEqual(self.inputs.release(), {"released": 1})
        self.transport.send.assert_called_with(self.frame, (2047, 1199), 3, 50, 1)
        self.assertEqual(self.inputs.release(), {"released": 0})

    def test_secure_window_and_invalid_actions_fail_before_dispatch(self):
        self.api.protected.return_value = [(1, 2, 3, 4)]
        for method, options in [("pressKey", dict(key="a")), ("typeText", dict(text="a")),
                                ("click", dict(x=5, y=6))]:
            with self.assertRaisesRegex(Failure, "unsupported"):
                self.dispatch(method, **options)
        self.api.protected.return_value = []
        self.inputs.maps["win"] = self.mapping
        with self.assertRaisesRegex(Failure, "out_of_bounds"):
            self.dispatch("drag", fromX=0, fromY=0, toX=1024, toY=0)
        self.transport.send.assert_not_called()

    def test_unconfirmed_release_cannot_clear_held_state(self):
        self.dispatch("sendKeyEvent", key="Shift", direction="down")
        self.transport.geometry.return_value = None
        with self.assertRaisesRegex(Failure, "native_failure"):
            self.inputs.release()
        self.assertEqual(len(self.inputs.held_rows()), 1)
        self.transport.send.assert_called_once()


def private_x11(binary, display, *args):
    if not re.fullmatch(":[0-9]+", display) or Path("/tmp/.X11-unix/X" + display[1:]).exists():
        raise RuntimeError("requested private Xvfb display unavailable")
    with TemporaryDirectory(prefix="agistack-x11-") as directory:
        authority = Path(directory) / "Xauthority"
        authority.touch(mode=0o600)
        env = dict(PATH="/usr/bin:/bin", HOME=directory, XDG_RUNTIME_DIR=directory,
                   XDG_CACHE_HOME=directory, XAUTHORITY=str(authority), GDK_BACKEND="x11",
                   AGISTACK_PRIVATE_X11_FIXTURE="1")
        # Never connect to a user's display or fall back to another one.
        subprocess.run(["xauth", "-q"], env=env, check=True, text=True,
                       input=f"add {display} MIT-MAGIC-COOKIE-1 {secrets.token_hex(16)}\n")
        with subprocess.Popen([binary, display, "-nolisten", "tcp", "-auth", str(authority),
                               "-screen", "0", "1280x900x24"], env=env) as xvfb:
            try:
                env["DISPLAY"] = display
                for _ in range(50):
                    if xvfb.poll() is not None:
                        raise RuntimeError("Xvfb startup failed")
                    if Path("/tmp/.X11-unix/X" + display[1:]).exists():
                        break
                    time.sleep(.05)
                subprocess.run(["dbus-run-session", "--", "/usr/bin/python3", "-B", *args],
                               env=env, check=True, timeout=50)
            finally:
                xvfb.terminate()


def fixture():
    if not os.environ.get("AGISTACK_PRIVATE_X11_FIXTURE"):
        raise RuntimeError("this fixture requires a private test display")
    import gi
    gi.require_version("Gtk", "3.0")
    gi.require_version("Atk", "1.0")
    gi.require_version("GdkX11", "3.0")
    from gi.repository import Atk, Gtk, Gdk, GLib, GdkX11
    GLib.set_prgname("CUATest")
    Gtk.init([])
    Atk.get_root().set_name("CUATest")
    window = Gtk.Window(title="CUA Target")
    window.set_default_size(440, 300)
    window.set_focus_on_map(False)
    window.move(60, 55)
    window.add_events(Gdk.EventMask.ALL_EVENTS_MASK)
    layout = Gtk.Box(orientation=Gtk.Orientation.VERTICAL)
    entry = Gtk.Entry()
    entry.get_accessible().set_name("Test text")
    button = Gtk.Button(label="Test click")
    layout.pack_start(entry, False, False, 0)
    layout.pack_start(button, False, False, 0)
    window.add(layout)
    window.show_all()
    password_window = Gtk.Window(title="Protected")
    password_window.set_focus_on_map(False)
    password_window.move(580, 20)
    password = Gtk.Entry()
    password.set_visibility(False)
    password.set_text("password-redaction-sentinel")
    password_window.add(password)
    password_window.show_all()

    def event(_win, value):
        if value.type in (Gdk.EventType.KEY_PRESS, Gdk.EventType.KEY_RELEASE):
            print(json.dumps(["key", value.type == Gdk.EventType.KEY_PRESS,
                              Gdk.keyval_name(value.keyval), int(value.state)]), flush=True)
            return True
        if value.type in (Gdk.EventType.BUTTON_PRESS, Gdk.EventType.BUTTON_RELEASE, Gdk.EventType.MOTION_NOTIFY,
                          Gdk.EventType.SCROLL):
            print(json.dumps([value.type.value_nick, int(value.x), int(value.y), int(value.state)]), flush=True)
            return True
        return False

    window.connect("event", event)
    entry.connect("changed", lambda e: print(json.dumps(["text", e.get_text()]), flush=True))
    print(json.dumps(["ready", window.get_window().get_xid()]), flush=True)
    Gtk.main()


def desktop_state(x):
    """Measure the physical pointer and focused XID from the independent test client."""
    from x11 import bind, ref, XID, Int, Ptr
    focus, status = XID(), Int()
    root, child, px, py, wx, wy, mask = XID(), XID(), Int(), Int(), Int(), Int(), Int()
    bind(x.x, "XGetInputFocus", Int, Ptr, Ptr, Ptr)(x.d, ref(focus), ref(status))
    query = bind(x.x, "XQueryPointer", Int, Ptr, XID, Ptr, Ptr, Ptr, Ptr, Ptr, Ptr, Ptr)
    if not query(x.d, x.root, ref(root), ref(child), ref(px), ref(py), ref(wx), ref(wy), ref(mask)):
        raise RuntimeError("cannot read private Xvfb pointer state")
    return focus.value, px.value, py.value, mask.value


if __name__ == "__main__":
    fixture()
