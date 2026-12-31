import AppKit
import ApplicationServices

func attribute(_ el: AXUIElement, _ key: String) -> CFTypeRef? {
  var result: CFTypeRef?
  guard AXUIElementCopyAttributeValue(el, key as CFString, &result) == .success else { return nil }
  return result
}

func element(_ el: AXUIElement, _ key: String) -> AXUIElement? {
  guard let v = attribute(el, key), CFGetTypeID(v) == AXUIElementGetTypeID() else { return nil }
  return (v as! AXUIElement)
}

private func set(_ el: AXUIElement, _ key: String, _ value: CFTypeRef) throws {
  try DesktopStatus.current.requireReady()
  guard AXUIElementSetAttributeValue(el, key as CFString, value) == .success else {
    throw Failure("ax_write_failed", "control rejected the requested change")
  }
}

func belongs(_ el: AXUIElement, _ pid: pid_t) -> Bool {
  var actual: pid_t = 0
  return AXUIElementGetPid(el, &actual) == .success && actual == pid
}

func bounds(_ el: AXUIElement) -> CGRect? {
  var origin = CGPoint.zero
  var size = CGSize.zero
  guard let pos = attribute(el, kAXPositionAttribute), CFGetTypeID(pos) == AXValueGetTypeID(),
    let dim = attribute(el, kAXSizeAttribute), CFGetTypeID(dim) == AXValueGetTypeID(),
    AXValueGetValue(pos as! AXValue, .cgPoint, &origin),
    AXValueGetValue(dim as! AXValue, .cgSize, &size),
    [origin.x, origin.y, size.width, size.height].allSatisfy({ $0.isFinite && abs($0) <= 1_000_000 }
    )
  else { return nil }
  return CGRect(origin: origin, size: size)
}

func secure(_ el: AXUIElement) -> Bool {
  var value: CFTypeRef?
  switch AXUIElementCopyAttributeValue(el, kAXSubroleAttribute as CFString, &value) {
  case .success: return value as? String == kAXSecureTextFieldSubrole
  case .attributeUnsupported, .noValue: return false
  default: return true
  }
}

func uniquelyVisible(_ window: AXUIElement, _ frame: CGRect, _ pid: pid_t) -> Bool {
  guard attribute(window, kAXMinimizedAttribute) as? Bool == false, bounds(window) == frame,
    let all = attribute(AXUIElementCreateApplication(pid), kAXWindowsAttribute) as? [AXUIElement],
    all.count <= 128, all.contains(where: { CFEqual($0, window) })
  else { return false }
  // ScreenCaptureKit may omit an off-screen or minimized sibling window.
  return all.allSatisfy { CFEqual($0, window) || bounds($0)?.integral != frame.integral }
}

func acceptsInput(_ el: AXUIElement) -> Bool {
  var value: CFTypeRef?
  switch AXUIElementCopyAttributeValue(el, kAXEnabledAttribute as CFString, &value) {
  case .success: return value as? Bool == true
  case .attributeUnsupported, .noValue: return true
  default: return false
  }
}

// Native applications can publish arbitrary AX actions. Offer only actions
// the helper can perform in the current scope and check again before dispatch.
struct ControlActions {
  private(set) var names = [String]()
  private(set) var axis: String?

  init(_ control: AXUIElement, inWindow: Bool = false, finderItem: Bool = false) {
    guard acceptsInput(control) else { return }
    if inWindow && finderItem { names.append("AXSelect") }
    var actions: CFArray?
    guard AXUIElementCopyActionNames(control, &actions) == .success,
      let native = actions as? [String]
    else { return }
    if native.contains(kAXPressAction) { names.append(kAXPressAction) }
    guard inWindow else { return }
    if native.contains(kAXShowMenuAction) { names.append(kAXShowMenuAction) }
    guard attribute(control, kAXRoleAttribute) as? String == kAXScrollBarRole,
      let orientation = attribute(control, kAXOrientationAttribute) as? String,
      orientation == kAXVerticalOrientationValue || orientation == kAXHorizontalOrientationValue
    else { return }
    axis = orientation
    if native.contains(kAXIncrementAction) { names.append(kAXIncrementAction) }
    if native.contains(kAXDecrementAction) { names.append(kAXDecrementAction) }
  }
}

@MainActor
final class WindowDirectory {
  var windows = [String: AXUIElement]()
  var screenshot: PressMap?
  var rendererRequested = false
}

@MainActor
final class Target {
  let app: NSRunningApplication
  let root: AXUIElement
  // Window identities survive a new JS program selecting the same running
  // app in this session. AX element snapshots remain private to each handle.
  let directory: WindowDirectory
  let electron: Bool
  private var snapshot: Observation?
  private var screenshot: PressMap? {
    get { directory.screenshot }
    set { directory.screenshot = newValue }
  }

  init(_ app: NSRunningApplication, directory: WindowDirectory) {
    self.app = app
    self.directory = directory
    root = AXUIElementCreateApplication(app.processIdentifier)
    electron = app.bundleURL.map {
      FileManager.default.fileExists(atPath: $0.appendingPathComponent(
        "Contents/Frameworks/Electron Framework.framework").path)
    } ?? false
    AXUIElementSetMessagingTimeout(root, 1)
  }

  private func listWindows() throws -> [Object] {
    guard let list = attribute(root, kAXWindowsAttribute) as? [AXUIElement] else {
      throw Failure("ax_unavailable", "cannot read windows of the selected application")
    }
    var fresh = [String: AXUIElement]()
    var rows = [Object]()
    // A recreated window can have the same title and bounds. The host keeps
    // only a digest of this observation for a future permission recheck.
    let visible = VisibleWindow.ordered()?.filter { $0.pid == app.processIdentifier && $0.layer == 0 }
    for w in list.prefix(128) where belongs(w, app.processIdentifier) {
      let key = directory.windows.first { CFEqual($0.value, w) }?.key ?? UUID().uuidString
      fresh[key] = w
      var row: Object = [
        "windowId": key, "title": attribute(w, kAXTitleAttribute) as? String ?? "",
        "isMinimized": attribute(w, kAXMinimizedAttribute) as? Bool ?? false,
      ]
      if let r = bounds(w) {
        if let matches = visible?.filter({ $0.frame == r }), matches.count == 1 {
          row["observedNumber"] = matches[0].number
        }
        row["bounds"] = ["x": r.minX, "y": r.minY, "width": r.width, "height": r.height]
      }
      rows.append(row)
    }
    directory.windows = fresh
    if let screenshot, fresh[screenshot.windowID] == nil { directory.screenshot = nil }
    return rows
  }

  func dispatch(_ method: String, _ p: Object, inputs: VirtualInput) async throws -> Any {
    if method == "listWindows" { return try listWindows() }
    let windowID = p["windowId"] as? String
    let win = windowID.flatMap { directory.windows[$0] }
    if p["windowId"] != nil {
      guard let win, attribute(win, kAXRoleAttribute) != nil else {
        throw Failure("invalid_window", "refresh getWindows")
      }
    }
    let finder = app.bundleIdentifier == "com.apple.finder"
    if finder && ["typeText", "setValue", "selectText"].contains(method) {
      throw Failure("unsupported", "Finder text changes are disabled. Use selectItem for file rows")
    }
    func destination() throws -> InputDestination {
      guard let win, let windowID, let handle = p["appHandle"] as? String else {
        throw Failure("unsupported", "virtual input requires a window")
      }
      return InputDestination(app: app, root: root, window: win, appHandle: handle, windowID: windowID)
    }
    func pointer(_ control: AXUIElement? = nil) async throws -> Object {
      let target = try destination()
      let keep = method == "mouseMove"
        || (method == "toggleMouse" && p["direction"] as? String == "down")
      guard let map = screenshot, map.windowID == windowID else {
        throw Failure("screenshot_required", "capture this window before using coordinates")
      }
      screenshot = nil
      let receipt = try await inputs.pointer(method, p, target: target, map: map, elementTarget: control) {
        try self.verify($0, win)
        try self.press($0, p)
      }
      if keep { screenshot = map }
      return receipt
    }
    var effect = "unverified"
    switch method {
    case "getInputCapabilities": return try destination().capabilities()
    case "pressKey", "sendKeyEvent":
      let key = p["key"] as? String ?? ""
      if method == "pressKey" || !["Shift", "Control", "Alt", "Meta"].contains(key) {
        screenshot = nil
      }
      try inputs.keyboard(method, p, target: destination())
    case "show":
      // Only restore this exact window. Never activate the application, raise
      // a sibling, change keyboard focus explicitly or synthesize input.
      guard let win else { throw Failure("unsupported", "show requires a window") }
      guard let minimized = isMinimized(win) else {
        throw Failure("invalid_window", "cannot verify the selected window")
      }
      guard minimized else {
        return ["systemPointerMoved": false, "effect": "unchanged"] as Object
      }
      var settable = DarwinBoolean(false)
      guard
        AXUIElementIsAttributeSettable(win, kAXMinimizedAttribute as CFString, &settable) == .success,
        settable.boolValue
      else { throw Failure("unsupported", "the window does not support AX restore") }
      screenshot = nil
      snapshot = nil
      try set(win, kAXMinimizedAttribute, kCFBooleanFalse)
      if isMinimized(win) == false { effect = "matched" }
    case "getState":
      let previous = snapshot
      snapshot = nil
      var start = win ?? root
      if p["rootElementId"] != nil {
        guard let win, let previous, previous.id == p["snapshotId"] as? String,
          previous.windowID == windowID, let key = p["rootElementId"] as? String,
          let control = previous.elements[key]
        else { throw Failure("stale_element", "subtree needs the latest window snapshot") }
        try verify(control, win)
        try previous.revalidate(control, key: key)
        start = control
      }
      var observation = Observation(
        windowID: windowID, details: p["details"] as? Bool == true, finder: finder)
      let limit = min(500, max(1, p["maxElements"] as? Int ?? 150))
      let depth = min(30, max(1, p["maxDepth"] as? Int ?? 12))
      observation.visit(
        start, pid: app.processIdentifier, depth: 0, limit: limit, maxDepth: depth)
      var state: Object = [
        "snapshotId": observation.id, "tree": observation.lines.joined(separator: "\n"),
        "truncated": observation.truncated,
      ]
      // A shell-only Electron tree can look complete during renderer startup.
      // Do not infer control absence or produce a diff against that frame.
      if observation.truncated {
        state["observationStatus"] = observation.reachedLimit ? "limit" : "refreshing"
      } else if electron && win != nil && p["rootElementId"] == nil && !observation.hasWebArea {
        state["truncated"] = true
        state["observationStatus"] = "not_exposed"
      }
      state["appHandle"] = p["appHandle"]
      state["windowId"] = windowID
      if observation.details { state["elements"] = observation.rows }
      // Only retain AX identities for dispatch. Do not cache observed text.
      observation.rows.removeAll()
      observation.lines.removeAll()
      snapshot = observation
      return state
    case "screenshot", "getText":
      guard !inputs.held.contains(where: { $0.kind == "mouse" }) else {
        throw Failure("invalid_value", "release the held button before capturing a new map")
      }
      screenshot = nil
      guard let win, let windowID, let frame = bounds(win) else {
        throw Failure("invalid_window", "capture requires a window")
      }
      let (image, map) = try await capture(
        win, windowID: windowID, frame: frame, app: app, region: p["region"], ocr: method == "getText")
      screenshot = map
      return image
    case "toggleMouse", "drag": return try await pointer()
    case "click" where p["elementId"] == nil, "mouseMove" where p["elementId"] == nil,
      "scroll" where p["elementId"] == nil:
      return try await pointer()
    case "typeText":
      screenshot = nil
      guard let focused = element(root, kAXFocusedUIElementAttribute),
        let text = p["text"] as? String
      else { throw Failure("no_focus", "focus an editable field first") }
      try verify(focused, win)
      if win != nil {
        let target = try destination()
        guard CFEqual(try target.focusedControl(), focused) else {
          throw Failure("no_focus", "focus changed before typing")
        }
        guard let direct = acceptsSelectedText(focused) else {
          throw Failure("ax_unavailable", "cannot check the selected input control")
        }
        if !direct {
          try inputs.text(text, target: target, focus: focused)
          break
        }
      }
      try set(focused, kAXSelectedTextAttribute, text as CFString)
    case "listActions", "invoke", "click", "mouseMove", "setValue", "selectText",
      "performAction", "scroll":
      guard let observation = snapshot, observation.id == p["snapshotId"] as? String,
        observation.windowID == windowID, let key = p["elementId"] as? String,
        let control = observation.elements[key]
      else {
        throw Failure(
          "stale_element",
          "elementId expired or absent. Read getElements() in this program and select the current elementId from the returned array"
        )
      }
      // A React input event may already have changed the DOM while Chromium
      // still serves the previous AX value. Allow one publication interval,
      // then require the same snapshot, live window and complete field value.
      if electron && (method == "setValue" || method == "selectText" || p["expectedField"] != nil) {
        do { try await Task.sleep(for: .milliseconds(100)) } catch {
          throw Failure("stale_element", "content check interrupted")
        }
        guard snapshot?.id == observation.id, !app.isTerminated else {
          throw Failure("stale_element", "refresh before editing")
        }
        if let win, let windowID {
          guard let current = directory.windows[windowID], CFEqual(current, win),
            isMinimized(win) == false
          else { throw Failure("stale_window", "refresh before editing") }
        }
        try DesktopStatus.current.requireReady()
      }
      try verify(control, win)
      try observation.revalidate(control, key: key)
      if let guardValue = p["expectedField"] {
        guard let expected = guardValue as? Object, let fieldKey = expected["elementId"] as? String,
          let value = expected["value"] as? String, let field = observation.elements[fieldKey],
          win != nil, method == "invoke" || method == "setValue"
        else { throw Failure("invalid_value", "expected a field from this window snapshot") }
        try verify(field, win)
        try observation.revalidate(field, key: fieldKey)
        guard try observation.currentValue(field, key: fieldKey) == value else {
          throw Failure("stale_element", "existing content differs from the expected value")
        }
      }
      switch method {
      case "mouseMove": return try await pointer(control)
      case "click" where !plainClick(p) || !inputs.held.isEmpty:
        return try await pointer(control)
      case "listActions":
        return ControlActions(
          control, inWindow: win != nil, finderItem: observation.items[key] != nil
        ).names
      case "scroll":
        guard let win else { throw Failure("unsupported", "scroll requires a window") }
        screenshot = nil
        effect = try scroll(control, win, p)
      case "performAction":
        if p["action"] as? String == kAXShowMenuAction, p["argument"] == nil, win != nil {
          screenshot = nil
          try perform(kAXShowMenuAction, control, ControlActions(control, inWindow: true))
          break
        }
        guard finder, let win, p["action"] as? String == "AXSelect", p["argument"] == nil,
          let file = observation.items[key], acceptsInput(control)
        else {
          throw Failure(
            "unsupported", "use AXSelect on a Finder row or AXShowMenu on a supported window control")
        }
        screenshot = nil
        effect = try file.select(control, window: win, pid: app.processIdentifier)
      case "setValue":
        screenshot = nil
        guard let text = p["value"] as? String else {
          throw Failure("invalid_value", "expected text")
        }
        let before = try observation.currentValue(control, key: key)
        try set(control, kAXValueAttribute, text as CFString)
        effect = await textEffect(before: before, requested: text) {
          guard DesktopStatus.current == .ready, (try? observation.revalidate(control, key: key)) != nil
          else { return nil }
          return self.readBack(control, win) as? String
        }
      case "selectText":
        screenshot = nil
        _ = try observation.currentValue(control, key: key)
        try selectText(control, p)
      default:
        screenshot = nil
        try press(control, p)
      }
    default: throw Failure("unsupported", "operation unsupported by the macOS Accessibility helper")
    }
    return ["dispatched": true, "systemPointerMoved": false, "effect": effect] as Object
  }

  private func isMinimized(_ window: AXUIElement) -> Bool? {
    guard !app.isTerminated, belongs(window, app.processIdentifier),
      attribute(window, kAXRoleAttribute) as? String == kAXWindowRole,
      let current = attribute(root, kAXWindowsAttribute) as? [AXUIElement],
      current.contains(where: { CFEqual($0, window) })
    else { return nil }
    return attribute(window, kAXMinimizedAttribute) as? Bool
  }

  private func readBack(_ control: AXUIElement, _ win: AXUIElement?) -> CFTypeRef? {
    do { try verify(control, win) } catch { return nil }
    return attribute(control, kAXValueAttribute)
  }

  private func perform(_ name: String, _ control: AXUIElement, _ available: ControlActions) throws {
    guard available.names.contains(name)
    else { throw Failure("unsupported", "control does not offer the requested AX action") }
    try DesktopStatus.current.requireReady()
    guard AXUIElementPerformAction(control, name as CFString) == .success else {
      throw Failure("ax_write_failed", "the requested AX action could not be confirmed")
    }
  }

  private func scroll(_ control: AXUIElement, _ win: AXUIElement, _ p: Object) throws -> String {
    let dx = p["deltaLinesX"] as? Double ?? 0
    let dy = p["deltaLinesY"] as? Double ?? 0
    let available = ControlActions(control, inWindow: true)
    guard p["x"] == nil, p["y"] == nil, p["relative"] == nil,
      let axis = available.axis,
      (axis == kAXVerticalOrientationValue && dx == 0 && abs(dy) == 1)
        || (axis == kAXHorizontalOrientationValue && dy == 0 && abs(dx) == 1)
    else { throw Failure("unsupported", "use a single step along the selected AXScrollBar axis") }
    let before = attribute(control, kAXValueAttribute) as? Double
    let increase = dx + dy > 0
    try perform(increase ? kAXIncrementAction : kAXDecrementAction, control, available)
    guard let before, let after = readBack(control, win) as? Double
    else { return "unverified" }
    if before == after { return "unchanged" }
    return ((after > before) == increase) ? "matched" : "unverified"
  }

  private func press(_ control: AXUIElement, _ p: Object) throws {
    guard plainClick(p) else {
      throw Failure("unsupported", "only an unmodified AX press is supported")
    }
    guard ControlActions(control).names.contains(kAXPressAction) else {
      throw Failure(
        "not_pressable",
        "no AXPress action. For editable text use setValue(elementId, value) directly")
    }
    try DesktopStatus.current.requireReady()
    guard AXUIElementPerformAction(control, kAXPressAction as CFString) == .success else {
      throw Failure("ax_press_failed", "control did not accept AXPress")
    }
  }

  private func verify(_ el: AXUIElement, _ win: AXUIElement?) throws {
    guard !app.isTerminated, belongs(el, app.processIdentifier), !secure(el),
      attribute(el, kAXRoleAttribute) != nil
    else {
      throw Failure("invalid_element", "element unavailable or protected")
    }
    if let win, !CFEqual(el, win) {
      guard let owning = element(el, kAXWindowAttribute), CFEqual(win, owning) else {
        throw Failure("stale_element", "control no longer belongs to this window")
      }
    }
  }

  private func selectText(_ el: AXUIElement, _ p: Object) throws {
    guard let value = attribute(el, kAXValueAttribute) as? String,
      let text = p["text"] as? String, !text.isEmpty
    else {
      throw Failure("invalid_value", "selectText requires a nonempty text match")
    }
    let prefix = p["prefix"] as? String ?? ""
    let suffix = p["suffix"] as? String ?? ""
    let match = (value as NSString).range(of: prefix + text + suffix, options: .literal)
    guard match.location != NSNotFound else { throw Failure("missing_text", "text not found") }
    var range = CFRange(location: match.location + prefix.utf16.count, length: text.utf16.count)
    switch p["selectionType"] as? String ?? "select" {
    case "before": range.length = 0
    case "after":
      range.location += range.length
      range.length = 0
    case "select": break
    default: throw Failure("invalid_selection", "unknown selectionType")
    }
    guard let val = AXValueCreate(.cfRange, &range) else {
      throw Failure("invalid_selection", "invalid range")
    }
    try set(el, kAXSelectedTextRangeAttribute, val)
  }
}
