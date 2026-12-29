import AppKit
import ApplicationServices

private struct VisibleWindow {
  let number: CGWindowID
  let pid: pid_t
  let frame: CGRect
  let layer: Int
  let alpha: CGFloat

  init?(_ row: Object) {
    guard let number = row[kCGWindowNumber as String] as? CGWindowID,
      let pid = row[kCGWindowOwnerPID as String] as? pid_t,
      let layer = row[kCGWindowLayer as String] as? Int,
      let raw = row[kCGWindowBounds as String] as? Object,
      let frame = CGRect(dictionaryRepresentation: raw as CFDictionary)
    else { return nil }
    self.number = number
    self.pid = pid
    self.frame = frame
    self.layer = layer
    self.alpha = row[kCGWindowAlpha as String] as? CGFloat ?? 1
  }

  static func ordered() -> [VisibleWindow]? {
    guard let rows = CGWindowListCopyWindowInfo(
      [.optionOnScreenOnly, .excludeDesktopElements], kCGNullWindowID) as? [Object]
    else { return nil }
    let windows = rows.compactMap { VisibleWindow($0) }
    return windows.count == rows.count ? windows : nil
  }
}

// The public event API addresses a process. Window-number fields are hints,
// not an isolation boundary. Refuse a second possible destination in that PID.
@MainActor
struct InputDestination {
  let app: NSRunningApplication
  let root: AXUIElement
  let window: AXUIElement
  let appHandle: String
  let windowID: String

  var pid: pid_t { app.processIdentifier }

  func matches(_ other: InputDestination) -> Bool {
    !app.isTerminated && !other.app.isTerminated && pid == other.pid
      && windowID == other.windowID && CFEqual(window, other.window)
  }

  func checkedWindow() throws -> CGWindowID {
    guard AXIsProcessTrusted(), CGPreflightPostEventAccess() else {
      throw Failure("permission_required", "Accessibility event posting permission required")
    }
    guard !app.isTerminated, belongs(window, pid), let frame = bounds(window),
      !frame.isEmpty, uniquelyVisible(window, frame, pid),
      let siblings = attribute(root, kAXWindowsAttribute) as? [AXUIElement],
      siblings.allSatisfy({
        CFEqual($0, window) || attribute($0, kAXMinimizedAttribute) as? Bool == true
      }),
      let visible = VisibleWindow.ordered()?.filter({
        $0.pid == pid && ($0.layer == 0 || ($0.layer > 0 && $0.frame.intersects(frame)))
      }),
      visible.count == 1, let candidate = visible.first, candidate.layer == 0,
      candidate.frame.integral == frame.integral
    else { throw Failure("invalid_window", "event posting requires one unambiguous visible window") }
    if let focused = element(root, kAXFocusedWindowAttribute), !CFEqual(window, focused) {
      throw Failure("invalid_window", "a different window has keyboard focus")
    }
    return candidate.number
  }

  func focusedControl() throws -> AXUIElement {
    guard let focus = element(root, kAXFocusedUIElementAttribute),
      let owner = element(focus, kAXWindowAttribute), CFEqual(window, owner),
      belongs(focus, pid), acceptsInput(focus)
    else { throw Failure("no_focus", "focus a non-secure control in the target window") }
    var cursor = focus
    for _ in 0..<32 {
      guard !secure(cursor), belongs(cursor, pid) else { break }
      if CFEqual(cursor, window) { return focus }
      guard let parent = element(cursor, kAXParentAttribute) else { break }
      cursor = parent
    }
    throw Failure("no_focus", "cannot verify non-secure keyboard focus")
  }

  func capabilities() -> Object {
    let available = (try? checkedWindow()) != nil
    let focus = try? focusedControl()
    let keyboard = available && focus != nil
    let screenshot = CGPreflightScreenCaptureAccess() && !app.isTerminated
      && bounds(window).map { uniquelyVisible(window, $0, pid) } == true
    let pointer = available && screenshot
    let editable = focus.map { el in
      guard let direct = acceptsSelectedText(el) else { return false }
      return direct || (keyboard && textRole(el))
    } ?? false
    var limitations = [
      "Public process-directed events require a single unambiguous window. Apps can ignore them.",
      "Use a fresh full-window screenshot for each gesture. Protected regions are unavailable.",
      "Key codes use the US layout. Text is sent without the clipboard.",
    ]
    if app.bundleIdentifier == "com.apple.TextEdit" && !app.isActive {
      limitations.append(
        "Inactive TextEdit may ignore single clicks, mouse down/up or drags in the document. "
        + "Double-click can select a word. Verify the selection before editing.")
    }
    if !available { limitations.append("Check Accessibility permission and close other app windows.") }
    if !screenshot { limitations.append("Check Screen Recording and target window visibility.") }
    if focus == nil { limitations.append("Keyboard input requires verified, non-secure focus.") }
    return [
      "pointer": [
        "move": pointer, "click": pointer, "drag": pointer, "scroll": pointer,
        "toggle": pointer, "buttons": pointer ? ["left", "right", "middle"] : [],
        "doubleClick": pointer,
      ] as Object,
      "keyboard": [
        "text": editable && app.bundleIdentifier != "com.apple.finder",
        "press": keyboard, "hold": keyboard,
        "modifiers": keyboard ? ["shift", "control", "alt", "meta"] : [],
      ] as Object,
      "screenshot": screenshot, "overlay": pointer,
      "coordinateSpace": screenshot ? "screenshot" : "none", "limitations": limitations,
    ]
  }
}

func acceptsSelectedText(_ el: AXUIElement) -> Bool? {
  var settable = DarwinBoolean(false)
  switch AXUIElementIsAttributeSettable(el, kAXSelectedTextAttribute as CFString, &settable) {
  case .success: return settable.boolValue
  case .attributeUnsupported, .noValue: return false
  default: return nil
  }
}

func textRole(_ el: AXUIElement) -> Bool {
  guard let role = attribute(el, kAXRoleAttribute) as? String else { return false }
  return role == kAXTextFieldRole || role == kAXTextAreaRole || role == kAXComboBoxRole
}

private final class CursorPanel: NSPanel {
  override var canBecomeKey: Bool { false }
  override var canBecomeMain: Bool { false }
}

private final class CursorView: NSView {
  override var isFlipped: Bool { true }
  override func draw(_ dirtyRect: NSRect) {
    let arrow = NSBezierPath()
    arrow.move(to: CGPoint(x: 2, y: 2))
    for (x, y) in [(3, 23), (8, 18), (13, 27), (18, 24), (13, 16), (21, 16)] {
      arrow.line(to: CGPoint(x: x, y: y))
    }
    arrow.close()
    NSColor.systemIndigo.setFill()
    arrow.fill()
    NSColor.white.setStroke()
    arrow.lineWidth = 2
    arrow.stroke()
  }
}

@MainActor
final class CursorOverlay {
  private var panel: NSPanel?
  private var dismissal: Task<Void, Never>?

  func hide() {
    dismissal?.cancel()
    dismissal = nil
    panel?.orderOut(nil)
  }

  private func visible(_ number: CGWindowID, _ pid: pid_t, _ point: CGPoint, _ frame: CGRect) -> Bool {
    // WindowServer also lists screen-sized system layers (including transparent
    // ones). The panel is ordered immediately above a normal window, so it can
    // neither cover nor raise a higher-level window. Only an opaque sibling
    // at the same level can change the normal-window stack at the hotspot.
    guard let windows = VisibleWindow.ordered(),
      let top = windows.first(where: {
        $0.layer == 0 && $0.alpha > 0 && $0.pid != getpid() && $0.frame.contains(point)
      })
    else { return false }
    return top.pid == pid && top.number == number && top.frame.integral == frame.integral
  }

  func show(_ number: CGWindowID, pid: pid_t, at point: CGPoint, in frame: CGRect) -> Bool {
    guard let primary = NSScreen.screens.first, visible(number, pid, point, frame) else {
      hide()
      return false
    }
    dismissal?.cancel()
    let rect = CGRect(x: point.x - 2, y: primary.frame.maxY - point.y - 28, width: 24, height: 30)
    let cursor = panel ?? CursorPanel(
      contentRect: rect, styleMask: [.borderless, .nonactivatingPanel],
      backing: .buffered, defer: false)
    if panel == nil {
      cursor.isReleasedWhenClosed = false
      cursor.isOpaque = false
      cursor.backgroundColor = .clear
      cursor.hasShadow = false
      cursor.ignoresMouseEvents = true
      cursor.hidesOnDeactivate = false
      cursor.level = .normal
      cursor.collectionBehavior = [.ignoresCycle, .transient]
      cursor.contentView = CursorView(frame: CGRect(origin: .zero, size: rect.size))
      cursor.setAccessibilityElement(false)
      panel = cursor
    }
    cursor.setFrame(rect, display: true)
    cursor.order(.above, relativeTo: Int(number))
    // An inactive accessory can decline a relative order across processes.
    // A non-key, nonactivating panel may still be shown at its own level.
    if !cursor.isVisible && visible(number, pid, point, frame) { cursor.orderFrontRegardless() }
    cursor.displayIfNeeded()
    dismissal = Task { [weak self] in
      for _ in 0..<10 {
        do { try await Task.sleep(for: .milliseconds(100)) } catch { return }
        if self?.visible(number, pid, point, frame) != true { break }
      }
      self?.panel?.orderOut(nil)
    }
    return cursor.isVisible
  }
}
