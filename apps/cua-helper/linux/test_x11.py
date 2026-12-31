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


def run_graphical_session(env, *args, timeout):
    # Start the private accessibility bus headlessly. Only the fixture and
    # its children need a display. In particular, D-Bus activation must not
    # depend on Xvfb accepting clients or start Weston's lazy XWayland server.
    session = env.copy()
    graphics = [f"{k}={session.pop(k)}" for k in ("DISPLAY", "WAYLAND_DISPLAY", "GDK_BACKEND")
                if k in session]
    subprocess.run(["dbus-run-session", "--", "/usr/bin/env", *graphics,
                    "/usr/bin/python3", "-B", *args], env=session, check=True, timeout=timeout)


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
                run_graphical_session(env, *args, timeout=50)
            finally:
                xvfb.terminate()


def fixture():
    if not (os.environ.get("AGISTACK_PRIVATE_X11_FIXTURE") or os.environ.get("AGISTACK_PRIVATE_WAYLAND_FIXTURE")):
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
    window.set_decorated(False)
    window.set_default_size(440, 300)
    window.set_focus_on_map(False)
    # Weston 14 reports (32, 32) to GTK for frameless XWayland clients.
    # Place the real X window there too so both sources agree on its bounds.
    window.move(32, 32)
    window.add_events(Gdk.EventMask.ALL_EVENTS_MASK)
    layout = Gtk.Box(orientation=Gtk.Orientation.VERTICAL)
    entry = Gtk.Entry()
    entry.get_accessible().set_name("Test text")
    button = Gtk.Button(label="Test click")
    layout.pack_start(entry, False, False, 0)
    layout.pack_start(button, False, False, 0)
    window.add(layout)
    # A frameless XWayland client can prove its exact client bounds. Weston
    # decorates ordinary windows with an external frame of a different size.
    if os.getenv("AGISTACK_TEST_FRAMELESS_XWAYLAND"):
        window.realize()
        window.get_window().set_override_redirect(True)
    window.show_all()
    password_window = Gtk.Window(title="Protected")
    password_window.set_focus_on_map(False)
    password_window.move(580, 20)
    password = Gtk.Entry()
    password.set_visibility(False)
    password.set_text("password-redaction-sentinel")
    password_window.add(password)
    password_window.show_all()
    if os.getenv("AGISTACK_PRIVATE_X11_FIXTURE"):
        duplicates = [Gtk.Window(title="Duplicate") for _ in range(2)]
        for duplicate in duplicates:
            duplicate.set_default_size(190, 100)
            duplicate.set_focus_on_map(False)
            duplicate.move(850, 60)
            duplicate.show_all()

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
    surface = window.get_window()
    xid = surface.get_xid() if isinstance(surface, GdkX11.X11Window) else None
    print(json.dumps(["ready", xid]), flush=True)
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
