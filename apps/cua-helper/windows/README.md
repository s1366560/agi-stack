# Windows Computer Use helper

Desktop starts one local executable over private, length-framed stdio. It supports Microsoft UI Automation (UIA), targeted Win32 window messages, a visual cursor and Windows Graphics Capture (WGC) for a single window. Run at the ordinary desktop user's privilege level in an interactive Windows 10 version 2004 or newer session. Build with Windows PowerShell 5.1, the installed Windows WinMetadata files and .NET Framework 4.8 with WPF. Capture also requires WGC and a D3D11 graphics device.

## Build and run

Use `make cua-helper` from the repository root or invoke the compiler wrapper directly.

```powershell
powershell.exe -NoProfile -File apps/cua-helper/windows/build.ps1 -Output target/debug/agistack-cua-helper.exe
```

Installing the signed Computer Use package supplies the helper automatically. For a local build, run `make dev-desktop LOCAL_MARKET=1` and install the local package. The legacy development setting `helper_bin` only applies when the plugin has no packaged helper. The Rust client supplies the IPC-4 handshake and session over `--stdio`.

Release builds use Visual Studio Build Tools and `-Architecture x64` or `-Architecture arm64`. The native ARM64 package requires .NET Framework 4.8.1 and Windows on ARM. Runtime automation uses the packaged executable directly.

## Check desktop access

`capabilities` and `requestPermission` read the connection and lock state, the input desktop, the helper's elevation and capture support. Neither reads screen pixels, changes focus, requests elevation or opens settings. `openSettings` reports `opened: false`. The helper checks again before accessing an app or sending input.

- For `desktop_locked`, unlock the current session.
- For `desktop_unavailable`, reconnect to the same interactive session, finish any secure desktop prompt yourself and return to the default desktop. An unknown session state also blocks access.
- For `target_access_denied`, choose an ordinary window under the same Windows account. The helper rejects higher-integrity targets and targets whose identity it cannot verify.
- If `captureAvailable` is false on an unlocked desktop, check the reported guidance and use available UIA controls. Capture depends on both Windows Graphics Capture and a usable graphics device.

After fixing the issue, check the desktop and target again before confirming continuation. An interrupted gesture can return `native_failure` after sending some input. Verify the result before retrying. Session cleanup can still release keys and buttons on their original windows while access is blocked.

## Select a window

1. Grant access to the exact running process in Desktop settings. A `windows.<pid>.<startTimeTicks>` ID is tied to one process instance in this logon session. A restart requires new consent. Revoke old grants in settings.
2. Choose exactly one window from `app.getWindows()`. Recheck its title and ID after any change. For a minimized window, `win.show()` requests asynchronous restoration without activation.
3. Read `await cua.getCapabilities()` and `await win.getInputCapabilities()`. A protected window may still support individual UIA actions while capture, pointer and keyboard operations are disabled.

## Prefer application controls

- Read `win.getSnapshot()` before acting. Nested rows have a `parentId`. Pass `{rootElementId}` from the current snapshot for a subtree. Count and depth limits mark incomplete snapshots as truncated. Refresh IDs after a write, new observation or target change.
- Use `setValue` on a writable Edit field. Use `invoke` or an unmodified element click on a control offering Invoke. Pass the exact advertised `Expand`, `Collapse`, `Toggle`, `Select` or `Invoke` name to `win.performAction(elementId, name)`. For an advertised `AccessKey`, pass the exact `accessKeys` string as the third argument. This invokes the selected control directly.
- Use `win.scroll({elementId, deltaLinesY: 1})` for a single vertical UIA scroll step. Use the X axis for horizontal scrolling. Each step must be 1 or -1. Check the property's readback after a write or scroll.
- Password controls and their descendants are omitted from UIA reads. Other accessible content can still be private.

## Background window input

The helper checks the process instance, top-level HWND and target ownership. It uses public `PostMessageW` calls addressed to the selected HWND or a same-process child. It does not call system input injection, move the physical pointer, change global key state, switch focus or use the clipboard. The receiving application controls its own behavior and may activate itself, ignore messages or query physical key state. Elevated windows and applications that rely on raw input may reject the operation. Treat `dispatched` as queue acceptance only. Read the result back before deciding whether another action is safe.

- `win.typeText(text)` posts UTF-16 characters to the selected window's focused child when that child belongs to the same window and process. If an inactive classic Notepad window has no focused child, the helper checks for a single writable, visible and enabled multiline Edit control. It rejects ambiguous targets, other active windows, popups and protected controls. Other applications retain top-level window delivery when local focus is unavailable. Check the keyboard flags returned by `getInputCapabilities()`. Release keys and buttons first. Use up to 4096 UTF-16 units per operation.
- `win.pressKey("k", ["control"])` posts a balanced chord. Supported modifiers are `control`, `shift`, `alt` and `meta`. Applications that check physical modifier state may interpret a chord as an ordinary key. Use an advertised UIA action when available.
- Use `win.sendKeyEvent("Shift", "down")` and `win.sendKeyEvent("Shift", "up")` for an explicit hold. A new QuickJS program in the same session can obtain a fresh app handle and release the original hold on that same window.
- `inspect(await win.getScreenshot())` captures the selected window only. The pointer is excluded. The helper rejects the entire window when the UIA inspection finds a password field, foreign process or incomplete scan. It checks before and after capture. Custom-drawn information missing from UIA can still be visible. The image is a JPEG of at most 1024 pixels per side and 45 KiB. There is no display capture fallback.
- Use pixels from the most recent full screenshot or pass `relative: true` with integers in 0–999. The coordinate map lasts up to 30 seconds for one gesture in that session and window. A move can precede a click or a down/move/up sequence. A moved or resized window invalidates the map. Only client-area pixels are accepted. The non-activating, click-through Agent marker shows the virtual position briefly.
- Use `win.mouseMove([x, y])`, `win.click([x, y], {mouseButton: "right"})`, `win.click([x, y], {clickCount: 2})`, `win.scroll({x, y, deltaLinesY: 2})` or `win.drag([x, y], [endX, endY])`. Single clicks support left, right and middle. Multiple clicks use the left button. A drag stays bound to its original child HWND. For a manual drag, move first, call `win.toggleMouse("left", "down")`, move and call `win.toggleMouse("left", "up")`.
- Finish holds before changing windows. Use `getHeldInputs` and `releaseHeldInputs` for session cleanup. Stop, end and stdio closure interrupt pending gestures and attempt releases on their original HWNDs. If the target disappears or refuses delivery, verify application state before continuing.

## Native verification

Run on an idle, interactive Windows desktop with WGC available. Keep the physical mouse and keyboard idle during the test.

```powershell
powershell.exe -NoProfile -File apps/cua-helper/windows/test.ps1
```

The script compiles the helper, access policy tests and a separate fixture executable in `target\cua-windows-test`. It exercises locked, disconnected, protected and elevated cases without changing the user's desktop state, then probes the real interactive session through IPC. A WPF window verifies UIA writes, stale IDs, button effects, password redaction and capture refusal. A second WinForms window reports messages received by the application and its child HWND. The test checks decoded WGC pixels, keyboard and pointer messages, held-input isolation, overlay styles, stale geometry, cancellation during a long press, foreground identity and physical cursor position. It targets the fixture processes only and makes no model requests.
