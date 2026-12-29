"""Exercise actual native Wayland and XWayland GTK windows on a private headless Weston."""
import json
import os
from pathlib import Path
import re
import subprocess
import sys
from tempfile import TemporaryDirectory
import time
from unittest import TestCase

sys.path.insert(0, str(Path(__file__).resolve().parents[3] / "apps/cua-helper/linux"))
from atspi_backend import Atspi
import test_x11


def exercise(helper, backend):
    api, checks = Atspi(), TestCase()
    env = dict(os.environ, GDK_BACKEND="wayland" if backend == "wayland" else "x11")
    if backend == "x11":
        env["AGISTACK_TEST_FRAMELESS_XWAYLAND"] = "1"
    with subprocess.Popen(["/usr/bin/python3", "-B", test_x11.__file__], env=env,
                          stdout=subprocess.PIPE, text=True) as gtk:
        try:
            status, xid = json.loads(gtk.stdout.readline())
            checks.assertEqual(status, "ready")
            checks.assertEqual(xid is None, backend == "wayland")
            for _ in range(100):
                if any(app.pid == gtk.pid and len(api.windows(app)) == 2 for app in api.applications()):
                    break
                time.sleep(.05)
            code = """
                const app = await cua.getApp((await cua.findApps("CUATest"))[0].id);
                const win = (await app.getWindows()).find(w => w.title === "CUA Target");
                const initial = await win.getInputCapabilities();
                const entry = (await win.getElements()).find(e => e.canSetValue);
                const receipt = await win.setValue(entry.elementId, "Control only");
                const caps = await win.getInputCapabilities();
                const installed = (await cua.getCapabilities()).methods.includes("screenshot");
                let capture = false;
                try { capture = (await win.getScreenshot()).width > 0; } catch (e) {}
                if (!initial.keyboard.press) {
                    try { await win.pressKey("a"); return "unexpected key event"; } catch (e) {}
                    try { await win.click([4, 20]); return "unexpected click"; } catch (e) {}
                } else {
                    await win.pressKey("a");
                    await win.getScreenshot();
                    await win.click([45, 120]);
                }
                return [installed, receipt.effect, caps.pointer.click, caps.keyboard.press, caps.screenshot, capture];
            """
            req = dict(jsonrpc="2.0", id=1, method="tools/call",
                       params=dict(name="cua_run_code", arguments=dict(code=code)))
            proc = subprocess.run([helper.with_name("agistack-cua-mcp"), "--helper-bin", helper],
                                  input=json.dumps(req) + "\n", capture_output=True,
                                  text=True, check=True, timeout=30)
            reply = json.loads(proc.stdout)["result"]
            checks.assertFalse(reply["isError"], reply)
            available = backend == "x11"
            checks.assertEqual(json.loads(reply["content"][0]["text"])["output"]["result"],
                               [True, "matched", available, available, available, available])
        finally:
            gtk.terminate()
            gtk.wait(timeout=5)
        events = [json.loads(line) for line in gtk.stdout]
        checks.assertIn(["text", "Control only"], events)
        if available:
            checks.assertIn(["key", True, "a", 0], events)
            checks.assertIn(["button-press", 45, 120, 0], events)
        else:
            checks.assertFalse(any(evt[0] in ("button-press", "key") for evt in events))
        print("Linux", backend, "GTK control and per-window capabilities passed under Weston")


def main(helper):
    # Isolate the compositor, both GTK processes and all bus traffic from user sessions.
    with TemporaryDirectory(prefix="agistack-wayland-") as directory:
        env = dict(PATH="/usr/bin:/bin", HOME=directory, XDG_RUNTIME_DIR=directory,
                   XDG_CACHE_HOME=directory, WAYLAND_DISPLAY="wayland-cua",
                   AGISTACK_PRIVATE_WAYLAND_FIXTURE="1")
        log = Path(directory) / "weston.log"
        command = ["weston", "--backend=headless-backend.so", "--socket=wayland-cua",
                   "--idle-time=0", "--no-config", "--xwayland", f"--log={log}"]
        with subprocess.Popen(command, env=env) as weston:
            try:
                for _ in range(150):
                    output = log.read_text() if log.exists() else ""
                    match = re.search(r"xserver listening on display (:[0-9]+)", output)
                    if match and weston.poll() is None:
                        env["DISPLAY"] = match[1]
                        break
                    if weston.poll() is not None:
                        raise RuntimeError(output)
                    time.sleep(.05)
                if "DISPLAY" not in env:
                    raise RuntimeError("private XWayland server did not start")
                for backend in ("wayland", "x11"):
                    subprocess.run(["dbus-run-session", "--", "/usr/bin/python3", "-B", __file__, helper, backend],
                                   env=env, check=True, timeout=45)
            finally:
                weston.terminate()


if __name__ == "__main__":
    if os.getenv("AGISTACK_PRIVATE_WAYLAND_FIXTURE"):
        exercise(Path(sys.argv[1]), sys.argv[2])
    else:
        main(sys.argv[1])
