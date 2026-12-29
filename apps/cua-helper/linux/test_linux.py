"""Exercise an isolated AT-SPI registry with a synthetic accessible application."""

import hashlib
import hmac
import json
import os
from pathlib import Path
import secrets
import struct
import subprocess
import sys
from tempfile import TemporaryDirectory
from threading import Thread
import unittest

from gi.repository import Gio, GLib

import atspi_backend as spi

VERSION = "AgiStackComputerUseIPC-4"
HELPER = Path(os.environ.get("AGISTACK_LINUX_TEST_HELPER",
                             Path(__file__).resolve().parents[3] / "target/debug/agistack-cua-helper")).resolve()


# The real registry supplies process IDs and unique D-Bus names. The synthetic
# application exports its own accessible controls, with independent write counts.
INTERFACES = Gio.DBusNodeInfo.new_for_xml("""
<node>
 <interface name="org.a11y.atspi.Accessible">
  <property name="Name" type="s" access="read"/>
  <property name="Parent" type="(so)" access="read"/>
  <property name="ChildCount" type="i" access="read"/>
  <method name="GetChildAtIndex"><arg type="i" direction="in"/><arg type="(so)" direction="out"/></method>
  <method name="GetInterfaces"><arg type="as" direction="out"/></method>
  <method name="GetRole"><arg type="u" direction="out"/></method>
  <method name="GetAttributes"><arg type="a{ss}" direction="out"/></method>
  <method name="GetRoleName"><arg type="s" direction="out"/></method>
  <method name="GetState"><arg type="au" direction="out"/></method>
 </interface>
 <interface name="org.a11y.atspi.Text">
  <property name="CharacterCount" type="i" access="read"/>
  <method name="GetText"><arg type="i" direction="in"/><arg type="i" direction="in"/><arg type="s" direction="out"/></method>
 </interface>
 <interface name="org.a11y.atspi.Action">
  <method name="GetActions"><arg type="a(sss)" direction="out"/></method>
  <method name="GetName"><arg type="i" direction="in"/><arg type="s" direction="out"/></method>
  <method name="DoAction"><arg type="i" direction="in"/><arg type="b" direction="out"/></method>
 </interface>
 <interface name="org.a11y.atspi.EditableText">
  <method name="SetTextContents"><arg type="s" direction="in"/><arg type="b" direction="out"/></method>
 </interface>
 <interface name="org.a11y.atspi.Value">
  <property name="MinimumValue" type="d" access="read"/>
  <property name="MaximumValue" type="d" access="read"/>
  <property name="MinimumIncrement" type="d" access="read"/>
  <property name="CurrentValue" type="d" access="readwrite"/>
 </interface>
</node>
""")


class Fixture:
    def __init__(self):
        self.bus = spi.Atspi().bus
        self.owner = self.bus.get_unique_name()
        self.text = "hello"
        self.secure_reads = 0
        self.clicks = 0
        self.action_name = "click"
        self.scroll = 5.0
        self.nodes = {
            spi.ROOT: ("application", "Fixture", ["/win", "/other"]),
            "/win": ("frame", "Test", ["/input", "/apply", "/secret", "/bar", "/secret_attr", "/secret_id"]),
            "/other": ("frame", "Other", []),
            "/input": ("entry", "Message", []),
            "/apply": ("push button", "Apply", []),
            "/secret": ("password text", "sentinel-should-not-be-read", []),
            "/secret_attr": ("entry", "sentinel-secret-attribute", []),
            "/secret_id": ("entry", "sentinel-secret-role", []),
            "/bar": ("scroll bar", "Vertical Scroll", []),
        }
        for path in self.nodes:
            for interface in INTERFACES.interfaces:
                self.bus.register_object(path, interface, self.method, self.get, self.set)
        spi.call(self.bus, spi.REGISTRY, "org.a11y.atspi.Socket", "Embed", "((so))", (self.owner, spi.ROOT))
        self.loop = GLib.MainLoop()
        self.worker = Thread(target=self.loop.run, daemon=True)
        self.worker.start()

    def get(self, bus, sender, path, interface, name):
        role, title, children = self.nodes[path]
        if name == "Name":
            if path.startswith("/secret") or role == "password text":
                self.secure_reads += 1
            return GLib.Variant("s", title)
        if name == "Parent":
            parent = next(k for k, v in self.nodes.items() if path in v[2])
            return GLib.Variant("(so)", (self.owner, parent))
        if name == "ChildCount":
            return GLib.Variant("i", len(children))
        if name == "CharacterCount":
            return GLib.Variant("i", len(self.text))
        values = {"MinimumValue": 0, "MaximumValue": 10, "MinimumIncrement": 2, "CurrentValue": self.scroll}
        return GLib.Variant("d", values[name])

    def set(self, bus, sender, path, interface, name, value):
        if path == "/bar" and name == "CurrentValue":
            self.scroll = value.unpack()
            return True
        return False

    def method(self, bus, sender, path, interface, name, params, request):
        role, title, children = self.nodes[path]
        args = params.unpack()
        if name == "GetRoleName":
            value = GLib.Variant("(s)", (role,))
        elif name == "GetRole":
            value = GLib.Variant("(u)", (40 if path == "/secret_id" else 79,))
        elif name == "GetAttributes":
            attrs = {"text-input-type": "password"} if path == "/secret_attr" else {}
            value = GLib.Variant("(a{ss})", (attrs,))
        elif name == "GetChildAtIndex":
            value = GLib.Variant("((so))", ((self.owner, children[args[0]]),))
        elif name == "GetInterfaces":
            extra = {"/input": [spi.EDITABLE, spi.TEXT], "/bar": [spi.VALUE], "/apply": [spi.ACTION]}
            value = GLib.Variant("(as)", (extra.get(path, []),))
        elif name == "GetState":
            value = GLib.Variant("(au)", ([(1 << spi.ENABLED) | (1 << spi.EDITABLE_STATE) | (1 << spi.VERTICAL)],))
        elif name == "GetActions":
            value = GLib.Variant("(a(sss))", ([("Click", "Clicks the button", ";;Alt+A")],))
        elif name == "GetName":
            value = GLib.Variant("(s)", (self.action_name,))
        elif name == "DoAction":
            self.clicks += 1
            value = GLib.Variant("(b)", (True,))
        elif name == "GetText":
            if role == "password text":
                self.secure_reads += 1
            value = GLib.Variant("(s)", (self.text[args[0]:args[1]],))
        elif name == "SetTextContents":
            self.text = args[0]
            if self.text == "secure-on-update":
                self.nodes[path] = "password text", "sentinel", []
            value = GLib.Variant("(b)", (True,))
        request.return_value(value)


def private_session(script, *args, timeout=30):
    # AT-SPI also creates a socket in the user's cache when DISPLAY is
    # absent. Separate D-Bus sessions alone would still share that path.
    with TemporaryDirectory(prefix="agistack-atspi-") as directory:
        env = {"PATH": "/usr/bin:/bin", "AGISTACK_PRIVATE_ATSPI_FIXTURE": "1",
               "XDG_RUNTIME_DIR": directory, "XDG_CACHE_HOME": directory, "HOME": directory}
        env["AGISTACK_LINUX_TEST_HELPER"] = str(HELPER)
        subprocess.run(["dbus-run-session", "--", "/usr/bin/python3", "-B", script, *args],
                       check=True, timeout=timeout, env=env)


class TestHelper(unittest.TestCase):
    def test_private_session(self):
        if not os.environ.get("AGISTACK_PRIVATE_ATSPI_FIXTURE"):
            # No access to the user's desktop or ordinary session bus.
            private_session(__file__)
            return
        fixture = Fixture()
        self.addCleanup(fixture.loop.quit)
        helper = HELPER
        with subprocess.Popen([helper, "--stdio"], stdin=subprocess.PIPE, stdout=subprocess.PIPE) as proc:
            try:
                self.exercise(proc, fixture)
            finally:
                proc.stdin.close()
                proc.wait(timeout=5)
            self.assertEqual(proc.returncode, 0)

    def exercise(self, proc, fixture):
        session = {}
        counter = 0

        def rpc(method, error=None, **p):
            nonlocal counter
            counter += 1
            body = json.dumps(dict(jsonrpc="2.0", id=counter, method=method, params={**session, **p})).encode()
            proc.stdin.write(struct.pack("<I", len(body)) + body)
            proc.stdin.flush()
            size, = struct.unpack("<I", proc.stdout.read(4))
            data = proc.stdout.read(size)
            self.assertNotIn(b"sentinel", data)
            result = json.loads(data)
            self.assertEqual(result["id"], counter)
            if error:
                self.assertEqual(result["error"]["data"]["kind"], error)
            else:
                self.assertNotIn("error", result)
                return result["result"]

        nonce, secret = secrets.token_hex(32), secrets.token_hex(32)
        rpc("initialize", "incompatible_client_version", client_api_version="obsolete")
        verified = rpc("initialize", secret=secret, nonce=nonce, client_api_version=VERSION)
        self.assertEqual(verified["proof"], hmac.new(secret.encode(), nonce.encode(), hashlib.sha256).hexdigest())
        self.assertFalse(rpc("capabilities")["systemInput"])
        self.assertTrue(rpc("requestPermission", permission="accessibility")["accessibility"])
        self.assertFalse(rpc("openSettings", permission="accessibility")["opened"])
        self.assertEqual(rpc("capabilities")["screenRecording"], "unsupported")
        session.update(session_id="sample", input_mode="background")
        rpc("begin_session", "invalid_session", input_mode="foreground")
        session.update(rpc("begin_session"))
        rpc("getCapabilities", "invalid_session", input_generation="stale")
        self.assertNotIn("pressKey", rpc("getCapabilities")["methods"])
        apps = rpc("listApps")
        self.assertEqual(rpc("list_apps")["apps"], apps)
        self.assertEqual(len(apps), 1)
        self.assertEqual(apps[0]["pid"], os.getpid())
        rpc("getApp", "app_unavailable", selector="Fixture")
        app = rpc("getApp", selector=apps[0]["id"])
        session.update(appHandle=app["appHandle"])
        windows = rpc("listWindows")
        rpc("getState", "invalid_window")
        session.update(windowId=windows[0]["windowId"], details=True)
        caps = rpc("getInputCapabilities")
        self.assertEqual(caps["coordinateSpace"], "none")
        self.assertFalse(caps["pointer"]["click"] or caps["keyboard"]["press"] or caps["screenshot"])
        rpc("screenshot", "unsupported")
        rpc("typeText", "unsupported", text="never dispatched")
        self.assertTrue(rpc("getState", maxElements=1)["truncated"])
        state = rpc("getState")
        self.assertFalse(state["truncated"])
        root, field, button, bar = state["elements"]
        self.assertEqual(field["parentId"], root["elementId"])
        self.assertTrue(field["canSetValue"])
        self.assertTrue(button["canPress"])
        self.assertEqual(button["actions"], ["click", "AccessKey"])
        self.assertEqual(field["value"], "hello")
        self.assertEqual(len(rpc("getState", rootElementId=button["elementId"],
                                 snapshotId=state["snapshotId"])["elements"]), 1)
        rpc("invoke", "stale_element", elementId=button["elementId"], snapshotId=state["snapshotId"])
        rpc("pressKey", "unsupported", key="A")
        rpc("click", "unsupported", x=2, y=5)
        rpc("getState", "unsupported", useSystemInput=True)

        def select(index):
            state = rpc("getState")
            return dict(snapshotId=state["snapshotId"], elementId=state["elements"][index]["elementId"])

        self.assertEqual(rpc("setValue", value="中文 café", **select(1))["effect"], "matched")
        self.assertEqual(fixture.text, "中文 café")
        self.assertEqual(rpc("scroll", deltaLinesY=-1, **select(3))["effect"], "matched")
        self.assertEqual(fixture.scroll, 3)
        target = select(2)
        rpc("invoke", "stale_element", windowId=windows[1]["windowId"], **target)
        fixture.nodes["/apply"] = "push button", "Changed", []
        rpc("invoke", "stale_element", **target)
        self.assertEqual(fixture.clicks, 0)
        target = select(2)
        fixture.action_name = "unavailable"
        rpc("invoke", "stale_element", **target)
        self.assertEqual(rpc("listActions", **select(2)), [])
        self.assertEqual(fixture.clicks, 0)
        fixture.action_name = "click"
        self.assertEqual(rpc("listActions", **select(2)), ["click", "AccessKey"])
        self.assertEqual(rpc("invoke", **select(2))["effect"], "unverified")
        self.assertEqual(fixture.clicks, 1)
        rpc("performAction", "unsupported", action="AccessKey", argument="Ctrl+C", **select(2))
        rpc("performAction", action="AccessKey", argument="Alt+A", **select(2))
        self.assertEqual(fixture.clicks, 2)
        result = rpc("setValue", value="secure-on-update", **select(1))
        self.assertEqual(result["effect"], "unverified")
        self.assertEqual(fixture.secure_reads, 0)
        rpc("stop_session")
        rpc("listWindows", "invalid_app_handle")
        rpc("end_session")
        rpc("getCapabilities", "invalid_session")


if __name__ == "__main__":
    unittest.main()
