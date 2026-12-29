# Linux Computer Use helper

The helper uses AT-SPI2 in the signed-in user's graphical session to identify running applications, windows and controls. On X11 and XWayland it can also capture one client window and send keyboard and pointer events directly to that window. It never activates a window, changes system focus, moves the physical pointer or injects global input. The target application may react to an event by changing its own UI or focus.

## Dependencies and startup

The baseline requires Python 3.9 or later at `/usr/bin/python3`, PyGObject with Gio and GLib, and the AT-SPI2 registry. Enable accessibility for the target application and desktop. Debian package names are listed below.

| Feature | Packages |
| --- | --- |
| Control actions on X11 and Wayland | `python3-gi gir1.2-glib-2.0 at-spi2-core dbus-daemon` |
| Optional X11 window capture, input and cursor | `libx11-6 libxres1 libxcomposite1 libxext6 python3-pil` |
| Additional packages for private GTK integration tests | `gir1.2-gtk-3.0 xvfb xauth` |

Run `make cua-helper` from the repository root. The resulting Python zipapp is `target/debug/agistack-cua-helper` unless `CARGO_TARGET_DIR` overrides the target directory. Use `make dev-desktop CUA=1` or set the plugin's `helper_bin` to its absolute path. The helper accepts only `--stdio` and communicates privately with the Rust client.

Run the host and target in the same desktop session. The client forwards `DBUS_SESSION_BUS_ADDRESS`, `XDG_RUNTIME_DIR`, `DISPLAY` and `XAUTHORITY`. A missing accessibility bus disables desktop actions. If the X server lacks X-Resource 1.2, Composite 0.2 or Shape 1.1, or a required X11 library is missing, control actions remain available. Native Wayland windows retain AT-SPI support even when XWayland is running.

## Selecting a target

- Choose an exact `linux.<pid>.<digest>` ID from the application catalog. The grant binds to one connection on one accessibility bus. Restarting the app or accessibility bus requires fresh consent.
- Select one window from `app.getWindows()`. Call `await win.getInputCapabilities()` on that exact window. X11 input requires a mapped client whose server-reported local process ID, title and screen bounds match the AT-SPI window. A window manager that reports different frame bounds, remote X clients, or inaccessible subtrees can prevent a match.
- Use `win.getSnapshot()` for structured rows and `win.getSnapshot({rootElementId})` for a subtree. Nested rows carry `parentId`. Depth and node limits set `truncated`. A new tree read, attempted write or reset expires element references. Refresh them before further control actions.
- Prefer `setValue` on writable fields and `invoke` on controls with one supported action. An element click uses the same default action. Pass an advertised action to `win.performAction(elementId, name)`. An advertised `AccessKey` accepts a third argument copied from `accessKeys` and invokes the owning accessibility action. Use `win.scroll({elementId, deltaLinesY: 1})` on a vertical scroll bar or the corresponding X axis on a horizontal bar. Accessible scroll steps must be 1 or -1.

## Window input

A full `win.getScreenshot()` binds one gesture to that exact window for 30 seconds in this session. A fresh QuickJS program may reacquire the same app and window. A moved, resized or replaced window requires another capture. Cropped screenshots invalidate the map. Coordinates use the returned image's top-left origin and pixel dimensions, with a maximum side of 1024 pixels. For `relative: true`, both axes use integers from 0 to 999.

```js
const [target] = await cua.findApps("CUATest");
const app = await cua.getApp(target.id);
const win = (await app.getWindows()).find(w => w.title === "CUA Target");
const caps = await win.getInputCapabilities();
if (caps.pointer.drag) {
  const shot = await win.getScreenshot();
  if (shot.width === 440 && shot.height === 300) {
    const receipt = await win.drag([40, 160], [180, 170]);
    inspect(receipt);
  }
}
```

- Use `mouseMove` with a point or a current element ID. A move can precede a click or a paired `toggleMouse("left", "down")` and `toggleMouse("left", "up")`. Drag and click accept left, middle and right buttons. Only left supports a double click. Coordinate scroll accepts integer deltas of up to 40 lines per axis. A click-through Agent marker appears inside the window and disappears after idle time.
- Use `pressKey("a", ["control"])` for a shortcut. Pair each `sendKeyEvent` down with an up in the same window. A session reset, normal shutdown or termination request attempts to release any remaining synthetic holds on the original client.
- `typeText` uses AT-SPI EditableText insertion with a verified caret and no selection in a focused editor or sole unambiguous visible editor. Multiline input requires multiline support. With no editor, short printable ASCII text can be delivered as mapped X11 key events. Use `setValue` on an exact control for arbitrary Unicode replacements.
- X11 events use `XSendEvent`. Applications may ignore synthetic events. A receipt with `effect: "unverified"` confirms dispatch only. Check the resulting state before deciding on another action.

Password controls and their descendants are omitted from snapshots. The helper masks known password bounds before resizing or cropping XComposite captures. It checks before and after capture and refuses an incomplete protection scan. Protected windows reject synthetic keyboard and pointer input. Other visible or accessible content may still be sensitive. There is no screen-crop fallback, clipboard access, application launch or system input.

## Verification

Run `make test-cua-linux` to test the packaged helper, synthetic AT-SPI fixture and QuickJS/MCP integration. It also runs a real GTK application on a private Xvfb with an independent Xauthority and accessibility bus when Xvfb is available. Supply `AGISTACK_XVFB=/absolute/path/to/Xvfb` to use a custom binary. The default private display is `:89`. Set `AGISTACK_XVFB_DISPLAY` to another unused number such as `:91` if occupied. The test checks window events, hold cleanup, Chinese text insertion, protected pixels, physical pointer position and system focus. No model account is needed.

Run `/usr/bin/python3 -B -m unittest discover -s apps/cua-helper/linux` for the helper unit tests and isolated AT-SPI fixture alone.
