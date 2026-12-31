# Desktop Computer Use

Install the signed `agistack.cua` plugin on a Desktop version supporting
the CUA and Agent Runtime 1.2.0 service contracts for inline review. The plugin includes the native helper for
macOS, Windows and Linux on x86-64 and ARM64. Desktop verifies the local
variant and connects over private stdio in the signed-in user's session.
A mismatch with the `AgiStackComputerUseIPC-4` protocol fails during initialization.

## Getting started

Enable Computer Use and describe the task in chat. The local owner sees a
card for the verified app when a new capability is needed. **View** allows
inspection. **View and control** also allows input. The decision persists on
this device for the identified app. Declining an upgrade keeps view access.
Use the card or Computer Use settings to reduce or revoke saved access.
Tool approval, application access and OS permission are separate decisions.

Use `cua.getApp(id)` for reading. When the task requires input, request
`cua.getApp(id, {access: 'control'})` to avoid a second prompt. If the user
asked to open an installed app, the macOS helper can verify a unique local
identity and use `launchIfNeeded: true` with control access. Check
`launchIfNeeded` in the advertised capabilities first. Reuse a running
instance and read back the intended window and field before editing. A
missing value does not mean the field is empty. Check for user edits and
preserve existing content. After an uncertain write, inspect the result
before deciding the next step. Never replay the whole script to verify it.

For local testing, run `make plugin-local PLUGIN=agistack.cua` followed by
`make dev-desktop LOCAL_MARKET=1` and install the local package. Both build
the current platform's helper. Only older packages and direct development
adapters without a packaged helper use `helper_bin` or `AGISTACK_CUA_HELPER_BIN`.

Check `await cua.getCapabilities()` after permission changes.
A supported method may still be unavailable on a particular
control. The native helper verifies the application, window and control again
before acting.

| Platform | Target and observations | Supported input examples |
| --- | --- | --- |
| [macOS 14+](../apps/cua-helper/macos/README.md) | Running app with the exact bundle ID. Accessibility for AX, Screen Recording for window capture and Vision OCR. | AX actions and text, public CGEvent delivery to a verified process with a single eligible window. The app decides how to route events. |
| [Linux](../apps/cua-helper/linux/README.md) | Running process on the AT-SPI bus. XComposite capture requires a verified local X11 or XWayland window. | AT-SPI text and actions, XSendEvent to a matching window. Native Wayland retains AT-SPI actions only. |
| [Windows](../apps/cua-helper/windows/README.md) | Process and start time in the current desktop session. Windows Graphics Capture for permitted windows. | UI Automation and window messages to a validated HWND. Some apps ignore messages or depend on physical modifier state. |

Linux and Windows require a new grant when the target restarts. Background
actions reuse the application's existing grant. The helpers never fall back
to global input or activate a window to make an action work. A menu or window
restoration can change focus through the application or OS. Use an advertised
`AccessKey` only with its exact element and an entry from `row.accessKeys`.

## Permission checks and interrupted tasks

Opening the permissions page or returning from System Settings checks the
active helper again. Refresh performs the same check. A successful settings
jump alone cannot authorize an action. The desktop owner can request a missing
macOS permission from the matching row. If the jump fails, open **System
Settings > Privacy & Security**, choose **Accessibility** or **Screen Recording**
and check the application named by macOS. Return to the desktop app to verify
the result. If macOS asks you to reopen an app, follow that prompt.

Windows requires an interactive, unlocked desktop and access to the intended
target. On Linux, check the session bus and AT-SPI service. A native Wayland
window can expose accessibility actions even when targeted keys and captures
are unavailable. Changing a Computer Use grant does not grant OpenSky access.
Its screen sharing controls are described in [OpenSky](opensky.md).

When macOS requires a permission, select the system authorization action in
the original chat. Only that action enables automatic continuation for the
requesting task. The client checks the permission, unlocked device, original
process and any selected window again. Returning to the app alone grants
nothing. Use **Cancel automatic continuation** to stop waiting without
changing saved access. An expired wait, a restart or an older helper may
require manual **Continue** after verification. Older signed packages keep
their settings-based flow. A replaced window or an unconfirmed action may
require inspecting the recorded result and issuing a fresh instruction.

## Helper updates

A policy update with an unchanged helper reuses the active process. A changed
helper waits for the running operation, including a whole QuickJS program.
The host probes the candidate and verifies that the previous helper released
held keys and buttons before switching. A failed startup keeps the previous
helper active. Unconfirmed release blocks new input. Verify the input state
before retrying the update. A successful switch refreshes permissions and
invalidates old handles. It leaves paused tasks waiting for confirmation.

## Background mouse and keyboard

Check `(await cua.getCapabilities()).methods` for `getInputCapabilities`
before using the extension on an older helper. Ask the exact window about
support, including limitations. A true flag means the helper can attempt
delivery. A native application may ignore synthetic events. After dispatch,
read back a visible result before deciding on any further action.

```js
const app = await cua.getApp('authorized-id');
const matches = (await app.getWindows()).filter(w => w.title === 'Test');
if (matches.length !== 1) return { matches: matches.length };
const [win] = matches;
const caps = await win.getInputCapabilities();
if (!caps.screenshot || !caps.pointer.move || caps.coordinateSpace !== 'screenshot') {
  return caps.limitations;
}
const image = await win.getScreenshot();
const center = [Math.floor(image.width / 2), Math.floor(image.height / 2)];
return await win.mouseMove(center);
```

Prefer an exact element from a fresh snapshot. For coordinates take a full
window screenshot first. The origin is the top left of the returned image.
Use pixels or `{relative:true}` with coordinates from 0 to 999. Refresh
after each gesture, layout change or 30 seconds. A crop cannot arm input.
When `overlay` is supported the native cursor marker lets clicks pass through.
The action receipt can include `virtualCursor`, `overlayVisible` and
`systemPointerMoved`. The Live panel shows the most recent receipt and
held count for the selected session without exposing text or key names.

| Intent | Examples on a compatible window |
| --- | --- |
| Control or point | `win.click(elementId)`, `win.mouseMove([50,60])` |
| Mouse buttons | `win.click([50,60], {mouseButton:"middle"})`, `win.click([50,60], {clickCount:2})` |
| Scroll or drag | `win.scroll({x:50,y:60,deltaLinesY:1})`, `win.drag([50,60],[120,90])` |
| Mouse hold after moving | `win.toggleMouse("left","down")` then `win.toggleMouse("left","up")` |
| Text or shortcut | `win.typeText("中文")`, `win.pressKey("a",["control"])` |
| Key hold | `win.sendKeyEvent("Shift","down")` then `win.sendKeyEvent("Shift","up")` |

Await each call. Pair holds with a release in a `finally` block on the same
window. For an interrupted session use `cua_reset` or **Reset session input**
in Computer Use Live. This releases holds and clears the session's handles.
Pause automation to
stop new writes and drain held inputs. A failed or unconfirmed release
requires checking the target before continuing. The public APIs cannot
guarantee that a closed or unresponsive app processes a release.

### Implementation references

The [Cua project](https://github.com/trycua/cua) demonstrates separating the
agent loop from native computer control. [pywinauto](https://github.com/pywinauto/pywinauto)
documents the practical differences between Win32 messages and UI Automation.
For X11, [xdotool](https://github.com/jordansissel/xdotool) describes the
limitations of window-directed synthetic events and
[python-xlib](https://github.com/python-xlib/python-xlib) illustrates window
and extension handling. These projects are design references. The bundled
helpers use platform APIs directly. In particular the Linux helper requires
X-Resource ownership checks and never routes events through XTest.

## Observe, act once, verify

Desktop exposes `cua_run_code`, `cua_get_api_reference`, `cua_reset` and the
low-level `cua` tool. Standalone MCP exposes the first three. Each QuickJS
program starts fresh. Use top-level await and return only the evidence needed.
This example targets a disposable editor with a known window and unique field.
Replace the two target strings with the selected application's exact values.

```js
const app = await cua.getApp('authorized-id');
const windows = (await app.getWindows()).filter(w => w.title === 'Test');
if (windows.length !== 1) return { windows: windows.length };
const [win] = windows;
const target = { title: 'Message', canSetValue: true };
const before = await win.waitForElement(target);
if (before.status !== 'matched') return before;
const receipt = await win.setValue(before.element.elementId, '中文 café');
const after = await win.waitForElement({ ...target, value: '中文 café' }, { timeoutMs: 2000 });
return { receipt, status: after.status };
```

- `getSnapshot()` returns the latest `snapshotId`, `tree`, `elements` and
  `truncated`. The defaults are 150 controls and depth 12, capped at 500 and
  30. A new read replaces previous IDs on that app handle. For a subtree,
  pass `{rootElementId}` from the latest read when `caps.rootElementId` is true.
- `getSnapshot({showDiff:true})` compares the previous complete structured
  observation in this session with the same handle, window and limits.
  Structural paths and roles determine which slots changed. Updated and
  added rows carry fresh IDs. Removed slots carry only path and role.
  A reordered list can change many slots. Re-read before using an unchanged
  control. A subtree, missing baseline or clipped data prevents comparison and
  returns the full observation. Do not combine a subtree with a diff.
- `waitForElement` compares every supplied field exactly. It polls reads
  for up to 2 seconds by default, configurable from 1 to 10,000 ms. A unique
  match supplies an element and snapshot ID. Ambiguous or incomplete evidence
  returns immediately. Timeout means no match was confirmed. Each poll
  rechecks authorization and the automation pause. It never repeats input.
- `dispatched` reports native delivery. An `effect` of `matched`, `unchanged`
  or `unverified` describes the observed property. The agent still needs to
  verify the requested outcome. If delivery is uncertain, observe the app in
  a new call before deciding how to proceed. Never replay a submission on
  timeout alone.

## Pixels and context

When text is missing from accessibility data, use `await win.getText()` on
macOS. Local Vision recognition has language correction disabled. Each line
has text, confidence and bounds in full screenshot pixels from the top left.
The response includes the full raster size and a truncation flag. Check
ambiguous identifiers independently. OCR produces no actionable IDs.

For a crop, supply `{region:{x:10,y:10,width:100,height:40}}` to `getText`
or `getScreenshot` within the window raster. Inspect a screenshot to send it
as an image. Only a fresh full window screenshot can provide the single-use
pixel mapping. The helper masks known secure fields or rejects capture. Other
sensitive content can remain visible in a window or its accessibility data.

On Desktop, omit an already examined screenshot from later model requests by
passing the following arguments to `cua_run_code`.

```json
{"code":"return null","screenshotHistory":{"release":["attachment-id"]}}
```

Use `restore` to revisit an available screenshot. Supply at most 64 distinct
IDs across both arrays. Only successful calls affect earlier CUA images in
the same session and provider. Fresh captures, user uploads and the original
transcript are preserved. The operation cannot restore images permanently
offloaded by compaction. Without a decision, history keeps its usual behavior.

## Verification

- Run `make test-cua-linux` for the isolated AT-SPI application and packaged
  helper through MCP. Run `make test-cua-windows` on an interactive Windows
  machine to build and exercise the WPF fixture.
- Run `make test-cua-macos` with Accessibility and Screen Recording granted.
  Run `make test-cua-apps` for the temporary Chrome, Finder and TextEdit tasks.
- Run `cargo test -p agistack-adapters-cua compiled_large_snapshot_projection_benchmark -- --nocapture`
  for a compiled comparison of unchanged 500-element observations.
- Live model runs are optional and billed. The [setup guide](../README.md#desktop-computer-use)
  describes what leaves the machine. Compare matched sets of 30 independently
  verified tasks with the same model and scenario mix. Record success, duplicate
  or out-of-scope writes, elapsed time, image sends, cache hits and misses, and
  total input tokens. Track the targets of at least 90% task success, zero
  duplicate or out-of-scope writes, 60% fewer image sends and 30% fewer input
  tokens separately. Offline transport tests cannot establish these results.

### Ten live background tasks on hosted desktops

The [CUA background desktop workflow](../.github/workflows/cua-background.yml)
uses one commit for both macOS 15 (Arm64) and Windows Server 2025 (x64).
Use a disposable graphical login with the required OS permissions. Close
TextEdit before starting on macOS. The Windows tests require the classic
Notepad with its Win32 Edit control.

```bash
AGISTACK_CUA_BACKGROUND_LIVE=1 AGISTACK_CUA_REAL_EDITORS=1 node --test --test-force-exit tests/e2e/cua/background_live.mjs
```

The test creates a private profile, launches `make dev-desktop CUA=1`, and
installs CUA from the Plugins tab. By default it signs and verifies a local
package. To test a published release, set the workflow input `public_version`
or export `AGISTACK_CUA_PUBLIC_VERSION` with the expected stable version
before running the command. For example, use `0.4.0` when that is the current
release. In this mode the Host builds with the Desktop product version, the
local market stays off, and all seven default plugins come from the official
market. The test verifies the signed v2 index and CUA archive independently,
then checks the install request, trusted signer, active version and source.
For installation alone, use the same environment variable with
`node --test --test-force-exit tests/e2e/cua/public_install.mjs`.

The model test runs after installation.
It grants access only to the editor and revokes it during cleanup. System
input stays blocked. A pinned llama.cpp build runs Qwen2.5-3B-Instruct
Q4_K_M on the runner CPU. The test checks the downloads against SHA-256
hashes and requires about 2.1 GB for the model.

Each round starts a new chat and a new synthetic line in a temporary file.
The model reads the document through CUA accessibility observations. It
chooses an editing operation and its arguments using a structured interface.
For double-clicks the model identifies the word. A native observer provides
word bounds, checked against the observed line and mapped to window-relative
coordinates. The plugin captures a fresh window screenshot before input.
The model receives text, without pixel data or the expected result. Only
the bounded `cua_run_code` calls for the current round can receive approval.

The tasks include appending digits, deleting, moving the caret, sending
separate key down and up events, inserting digits, correcting the last
character, selecting three different words and replacing a word. A fresh
CUA read supplies the model's final transcription. The verifier checks
that answer against independent native readback of the editor text and
selection, the tool sequence, cursor overlay for mouse actions and release
of held inputs. A monitor samples the foreground application or window and
the system pointer every 25 ms. Results in `target/cua-background/` are
retained for seven days, including partial results on failure.

The optional native probe checks further gestures separately. Inactive
TextEdit accepts double-click word selection but a single click, mouse
down/up or drag may leave its selection unchanged. An event receipt only
confirms dispatch. Other applications can also ignore targeted input.

Omit `AGISTACK_CUA_REAL_EDITORS` to run the separate AppKit or WinForms
fixture suite. It covers left, middle and right clicks, double-click,
scroll, drag, mouse movement, button down/up, shortcuts, key down/up and
Unicode text. Each fixture task requires one matching gesture and the model
must return the new random receipt. Fixture results and native probes do
not count toward live editor rounds.
