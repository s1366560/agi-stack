"""Exercise the packaged helper via real QuickJS and MCP on private D-Bus and Xvfb."""
import base64
from io import BytesIO
import json
import os
import shutil
import subprocess
import sys
import time
from pathlib import Path
from unittest import TestCase

sys.path.insert(0, str(Path(__file__).resolve().parents[3] / "apps/cua-helper/linux"))
from test_linux import Fixture, private_session
import test_x11


def main(helper):
    fixture = Fixture()
    checks = TestCase()
    code = """
        const caps = await cua.getCapabilities();
        if (!caps.methods.includes("waitForElement") || caps.methods.includes("screenshot"))
            throw new Error("incorrect Linux capabilities");
        const apps = await cua.findApps("Fixture");
        if (apps.length !== 1) throw new Error("expected exactly the private fixture");
        const app = await cua.getApp(apps[0].id);
        const win = (await app.getWindows()).find(w => w.title === "Test");
        try {
            await win.getScreenshot();
            throw new Error("unexpected image");
        } catch (err) {
            if (!String(err).includes("UNSUPPORTED_OPERATION")) throw err;
        }
        const first = await win.getSnapshot();
        const input = first.elements.find(e => e.canSetValue);
        const receipt = await win.setValue(input.elementId, "中文 café");
        const read = await win.waitForElement({title:"Message", value:"中文 café"});
        const diff = await win.getSnapshot({showDiff:true});
        const ready = await win.waitForElement({title:"Apply", canPress:true});
        await win.invoke(ready.element.elementId);
        const timeout = await win.waitForElement({title:"Not here"}, {timeoutMs:100});
        const fresh = await win.getSnapshot();
        const bar = fresh.elements.find(e => e.title === "Vertical Scroll");
        await win.scroll({elementId:bar.elementId,deltaLinesY:-1});
        const narrow = await win.getSnapshot({maxElements:1});
        return [receipt.dispatched,receipt.effect,read.status,diff.unchanged,timeout.status,narrow.truncated];
    """
    request = dict(jsonrpc="2.0", id=1, method="tools/call",
                   params=dict(name="cua_run_code", arguments=dict(code=code)))
    try:
        proc = subprocess.run([helper.with_name("agistack-cua-mcp"), "--helper-bin", helper],
                              input=json.dumps(request) + "\n", capture_output=True,
                              text=True, check=True, timeout=40)
        checks.assertNotIn("sentinel", proc.stdout)
        reply = json.loads(proc.stdout)["result"]
        checks.assertFalse(reply["isError"], reply)
        checks.assertEqual(json.loads(reply["content"][0]["text"])["output"]["result"],
                           [True, "matched", "matched", True, "timeout", True])
        checks.assertEqual(fixture.clicks, 1)
        checks.assertEqual(fixture.text, "中文 café")
        checks.assertEqual(fixture.scroll, 3)
        print("Linux AT-SPI and MCP verification passed")
    finally:
        fixture.loop.quit()


def assert_click_through(checks, display, target, original_children):
    """Independently verify the mapped cursor has pixels but cannot receive clicks."""
    from x11 import Attributes, Int, Ptr, XID, bind, ref
    added = set(display.children(target)) - original_children
    checks.assertEqual(len(added), 1, "expected one new overlay child on the GTK target")
    cursor = added.pop()
    attr = Attributes()
    checks.assertTrue(display.x.XGetWindowAttributes(display.d, cursor, ref(attr)))
    checks.assertEqual((attr.state, attr.x, attr.y), (2, 120, 130))  # IsViewable
    rectangles = bind(display.shape, "XShapeGetRectangles", Ptr, Ptr, XID, Int, Ptr, Ptr)

    def count(kind):
        n, ordering = Int(-1), Int()
        result = rectangles(display.d, cursor, kind, ref(n), ref(ordering))
        try:
            checks.assertTrue(display.sync(), "XShape query failed")
            return n.value
        finally:
            if result:
                display.x.XFree(result)

    checks.assertGreater(count(0), 0, "ShapeBounding must contain the visible marker")
    checks.assertEqual(count(2), 0, "ShapeInput must be empty for click-through")


def programs(helper, checks, display, target):
    from PIL import Image
    prelude = """
        const app = await cua.getApp((await cua.findApps("CUATest"))[0].id);
        const windows = await app.getWindows();
        const win = windows.find(w => w.title === "CUA Target");
        const secure = windows.find(w => w.title === "Protected");
    """
    server = [helper.with_name("agistack-cua-mcp"), "--helper-bin", helper]
    with subprocess.Popen(server, stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True) as proc:
        seq = 0

        def run(code, held=0):
            nonlocal seq
            seq += 1
            request = dict(jsonrpc="2.0", id=seq, method="tools/call",
                           params=dict(name="cua_run_code", arguments=dict(code=prelude + code)))
            print(json.dumps(request), file=proc.stdin, flush=True)
            line = proc.stdout.readline()
            checks.assertNotIn("redaction-sentinel", line)
            reply = json.loads(line)["result"]
            checks.assertFalse(reply["isError"], reply)
            result = json.loads(reply["content"][0]["text"])
            checks.assertEqual(len(result["held_inputs"]), held)
            return result["output"]["result"]

        try:
            checks.assertTrue(run("""
                const dup = windows.filter(w => w.title === "Duplicate");
                if (dup.length !== 2 || (await dup[0].getInputCapabilities()).screenshot) return false;
                try { await dup[0].getScreenshot(); return false; } catch (e) { return true; }
            """))
            checks.assertEqual(run("""
                const caps = await win.getInputCapabilities();
                const shot = await win.getScreenshot();
                return [(await cua.getCapabilities()).systemInput, caps.pointer.drag, caps.keyboard.hold,
                        caps.overlay, shot.width, shot.height, shot.mimeType];
            """), [False, True, True, True, 440, 300, "image/jpeg"])
            # New QuickJS context and appHandle, same native window and session.
            original_children = set(display.children(target))
            checks.assertTrue(run("return (await win.mouseMove([120, 130])).overlayVisible;"))
            assert_click_through(checks, display, target, original_children)
            # Live polls must not extend the cursor lifetime. Check while requests keep arriving.
            for _ in range(5):
                time.sleep(.35)
                run("return (await win.getInputCapabilities()).overlay;")
            checks.assertEqual(set(display.children(target)), original_children)
            checks.assertEqual(run("""
                const click = await win.click([120, 130], {modifiers:["shift"]});
                return [click.overlayVisible, click.systemPointerMoved, click.virtualCursor, click.effect];
            """), [True, False, dict(x=120, y=130, width=440, height=300), "unverified"])
            checks.assertTrue(run("""
                try { await win.click([10,120]); } catch(e) { return String(e).includes("screenshot"); }
                return false;
            """))
            checks.assertEqual(run("""
                const crop = await win.getScreenshot({region:{x:4, y:4, width:77, height:40}});
                try { await win.mouseMove([2,2]); } catch(e) { return [crop.width, crop.height]; }
                return null;
            """), [77, 40])
            checks.assertEqual(run("""
                await win.getScreenshot();
                const receipt = await win.drag([40,160], [180,170]);
                await win.getScreenshot();
                await win.scroll({x:100,y:190,deltaLinesY:1});
                return receipt.virtualCursor.x;
            """), 180)
            run("""
                await win.getScreenshot();
                await win.mouseMove([110, 230]);
                await win.toggleMouse("left", "down");
            """, held=1)
            run('await win.mouseMove([180, 240]); await win.toggleMouse("left", "up");')
            checks.assertEqual(run("""
                await win.pressKey("a", ["Ctrl"]);
                const inserted = await win.typeText("中文 café");
                return [inserted.effect, (await win.getElements()).find(e => e.canSetValue).value];
            """), ["matched", "中文 café"])
            checks.assertEqual(run("""
                const caps = await secure.getInputCapabilities();
                try { await secure.pressKey("Enter"); }
                catch (e) { return [caps.screenshot, caps.pointer.click, caps.keyboard.press]; }
                return null;
            """), [True, False, False])
            url = run('return (await secure.getScreenshot()).dataUrl;')
            secure = Image.open(BytesIO(base64.b64decode(url.split(",")[1])))
            checks.assertEqual(secure.getextrema(), ((0, 0), (0, 0), (0, 0)))
            # Move the same client from an independent X connection. Even a valid
            # earlier capture cannot authorize a gesture at the new position.
            from x11 import Int, Ptr, XID, bind
            run('await win.getScreenshot();')
            move = bind(display.x, "XMoveWindow", Int, Ptr, XID, Int, Int)
            move(display.d, target, 82, 95)
            display.sync()
            time.sleep(.2)
            checks.assertTrue(run('try { await win.click([34,111]); return false; } catch(e) { return true; }'))
            run('await win.sendKeyEvent("Shift","down");', held=1)
        finally:
            proc.stdin.close()
            proc.wait(timeout=8)
        checks.assertEqual(proc.returncode, 0)


def real_x11(helper):
    from atspi_backend import Atspi
    from x11 import X11
    api, display, checks = Atspi(), X11(), TestCase()
    with subprocess.Popen(["/usr/bin/python3", "-B", test_x11.__file__],
                          stdout=subprocess.PIPE, text=True) as gtk:
        try:
            status, target = json.loads(gtk.stdout.readline())
            checks.assertEqual(status, "ready")
            for _ in range(100):
                if any(app.pid == gtk.pid and len(api.windows(app)) == 4 for app in api.applications()):
                    break
                time.sleep(.05)
            before = test_x11.desktop_state(display)
            programs(helper, checks, display, target)
            time.sleep(.15)
            checks.assertEqual(test_x11.desktop_state(display), before)
        finally:
            gtk.terminate()
            gtk.wait(timeout=5)
        events = [json.loads(line) for line in gtk.stdout]
        checks.assertNotIn(["button-press", 34, 111, 0], events)
        checks.assertIn(["button-press", 120, 130, 1], events)
        checks.assertIn(["button-release", 180, 170, 256], events)
        checks.assertTrue(any(e[0] == "motion-notify" and e[3] & 256 for e in events), events)
        checks.assertIn(["scroll", 100, 190, 0], events)
        checks.assertIn(["button-release", 180, 240, 256], events)
        checks.assertIn(["key", True, "a", 4], events)
        checks.assertIn(["key", False, "Shift_L", 1], events)  # EOF cleanup
        checks.assertIn(["text", "中文 café"], events)
        print("Linux GTK input, XShape click-through, protected capture and physical pointer isolation passed")


if __name__ == "__main__":
    if os.environ.get("AGISTACK_PRIVATE_X11_FIXTURE"):
        real_x11(Path(sys.argv[1]))
    elif os.environ.get("AGISTACK_PRIVATE_ATSPI_FIXTURE"):
        main(Path(sys.argv[1]))
    else:
        private_session(__file__, sys.argv[1], timeout=50)
        xvfb = os.getenv("AGISTACK_XVFB") or shutil.which("Xvfb")
        if xvfb:
            test_x11.private_x11(xvfb, os.getenv("AGISTACK_XVFB_DISPLAY", ":89"), __file__, sys.argv[1])
        else:
            print("Xvfb unavailable, skipping private GTK test. Set AGISTACK_XVFB to enable.")
