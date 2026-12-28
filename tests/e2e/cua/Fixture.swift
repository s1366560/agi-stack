// A GUI fixture with independent feedback. No user documents or pasteboard access.
import AppKit

let app = NSApplication.shared
let out = URL(fileURLWithPath: CommandLine.arguments[1])

// A canvas-only label. Its contents must come from the screenshot, not AX.
final class Ticket: NSView {
  var text = "LANTERN"
  var downs = 0
  var clicks = 0
  var drags = 0
  var wheels = 0

  override func acceptsFirstMouse(for event: NSEvent?) -> Bool { true }
  override var mouseDownCanMoveWindow: Bool { false }
  override func mouseDown(with event: NSEvent) { downs += 1 }
  override func mouseUp(with event: NSEvent) { clicks += 1 }
  override func mouseDragged(with event: NSEvent) { drags += 1 }
  override func scrollWheel(with event: NSEvent) { wheels += 1 }

  override func draw(_ dirtyRect: NSRect) {
    NSColor.white.setFill()
    bounds.fill()
    (text as NSString).draw(
      at: NSPoint(x: 10, y: 1),
      withAttributes: [.font: NSFont.boldSystemFont(ofSize: 22), .foregroundColor: NSColor.black])
  }
}

// Keep these actions entirely inside the fixture. No system popup or physical
// input is required to independently count AX increments and menu requests.
final class ScrollProbe: NSView {
  var position = 0
  var menus = 0

  override func accessibilityPerformIncrement() -> Bool {
    position += 1
    setAccessibilityValue(position)
    return true
  }

  override func accessibilityPerformDecrement() -> Bool {
    position -= 1
    setAccessibilityValue(position)
    return true
  }

  override func accessibilityPerformShowMenu() -> Bool {
    menus += 1
    return true
  }

  // Present an extra native action unsupported by this helper.
  override func accessibilityPerformConfirm() -> Bool { true }
}

final class Probe: NSObject {
  let field = NSTextField(frame: NSRect(x: 25, y: 96, width: 320, height: 26))
  let toggle = NSButton(checkboxWithTitle: "CUA check", target: nil, action: nil)
  let scroll = ScrollProbe(frame: NSRect(x: 355, y: 20, width: 16, height: 120))
  var presses = 0
  var shortcuts = 0
  var pointerEvents = [[String: Any]]()
  var phase = ""
  private var cursorSeen = false

  // Inspect only the normal-window stack at the test's canvas hotspot. Keep
  // unrelated window titles, contents and process identifiers out of feedback.
  private func canvasSurface() -> String {
    guard let target = field.window, let primary = NSScreen.screens.first,
      let rows = CGWindowListCopyWindowInfo(
        [.optionOnScreenOnly, .excludeDesktopElements], kCGNullWindowID) as? [[String: Any]]
    else { return "unknown" }
    let point = CGPoint(
      x: target.frame.minX + 120, y: primary.frame.maxY - target.frame.minY - 80)
    for row in rows {
      guard row[kCGWindowLayer as String] as? Int == 0,
        (row[kCGWindowAlpha as String] as? CGFloat ?? 1) > 0,
        let raw = row[kCGWindowBounds as String] as? [String: Any],
        let rect = CGRect(dictionaryRepresentation: raw as CFDictionary), rect.contains(point)
      else { continue }
      if row[kCGWindowNumber as String] as? Int == target.windowNumber { return "fixture" }
      if rect.size == CGSize(width: 24, height: 30),
        abs(rect.minX + 2 - point.x) <= 1, abs(rect.minY + 2 - point.y) <= 1 {
        cursorSeen = true
        return "cursor"
      }
      return "covered"
    }
    return "unknown"
  }

  @objc func apply() {
    presses += 1
    publish()
  }

  func publish() {
    let surface = canvasSurface()
    let state: [String: Any] = [
      "presses": presses, "text": field.stringValue, "phase": phase,
      "checked": toggle.state == .on, "pid": getpid(),
      "position": scroll.position, "menus": scroll.menus,
      "clicks": ticket.clicks, "drags": ticket.drags, "wheels": ticket.wheels,
      "downs": ticket.downs, "pointerEvents": pointerEvents,
      "shortcuts": shortcuts, "frontmost": NSWorkspace.shared.frontmostApplication?.processIdentifier ?? 0,
      "pointerX": NSEvent.mouseLocation.x, "pointerY": NSEvent.mouseLocation.y,
      "canvasSurface": surface, "cursorSeen": cursorSeen,
      "minimized": field.window?.isMiniaturized ?? false,
    ]
    try? JSONSerialization.data(withJSONObject: state).write(to: out, options: .atomic)
  }
}
let probe = Probe()
let window = NSWindow(
  contentRect: NSRect(x: 80, y: 100, width: 380, height: 180),
  styleMask: [.titled, .closable, .miniaturizable], backing: .buffered, defer: false)
window.title = "AGI CUA Test"
let apply = NSButton(title: "CUA Apply", target: probe, action: #selector(Probe.apply))
apply.frame = NSRect(x: 210, y: 30, width: 140, height: 34)
probe.field.setAccessibilityLabel("CUA Input")
probe.field.stringValue = "initial"
probe.toggle.frame = NSRect(x: 25, y: 30, width: 170, height: 34)
let secret = NSSecureTextField(frame: NSRect(x: 25, y: 135, width: 320, height: 26))
secret.stringValue = "private-fixture-sentinel"
let ticket = Ticket(frame: NSRect(x: 38, y: 65, width: 280, height: 30))
// Synthetic text visible on the pixels of an otherwise masked secure field.
// The helper must mask its entire AX rectangle before feeding Vision.
let covered = Ticket(frame: secret.frame)
covered.text = "SENSITIVE"
probe.scroll.setAccessibilityElement(true)
probe.scroll.setAccessibilityRole(.scrollBar)
probe.scroll.setAccessibilityOrientation(.vertical)
probe.scroll.setAccessibilityLabel("CUA scroll")
probe.scroll.setAccessibilityEnabled(true)
probe.scroll.setAccessibilityValue(0)
for view in [apply, probe.toggle, probe.field, secret, covered, ticket, probe.scroll] {
  window.contentView?.addSubview(view)
}
window.initialFirstResponder = probe.field
app.setActivationPolicy(.regular)
window.orderFrontRegardless()
_ = window.makeFirstResponder(probe.field)
// Log only pointer events delivered to this process. Never use the monitor
// to route a gesture or update the independent NSView action counters.
let mouseEvents: NSEvent.EventTypeMask = [
  .leftMouseDown, .leftMouseUp, .leftMouseDragged, .scrollWheel,
]
_ = NSEvent.addLocalMonitorForEvents(matching: mouseEvents) { event in
  var info: [String: Any] = [
    "kind": event.type.rawValue, "target": event.window === window,
    "noWindow": event.windowNumber == 0,
  ]
  if event.window === window {
    info["x"] = event.locationInWindow.x
    info["y"] = event.locationInWindow.y
    info["onCanvas"] = ticket.frame.contains(event.locationInWindow)
  }
  if probe.pointerEvents.count == 12 { probe.pointerEvents.removeFirst() }
  probe.pointerEvents.append(info)
  return event
}
// Local events only. Count one fixture shortcut without recording user text.
_ = NSEvent.addLocalMonitorForEvents(matching: .keyDown) { event in
  if event.keyCode == 96 && event.modifierFlags.contains(.shift) {
    probe.shortcuts += 1
    return nil
  }
  return event
}
var other: NSWindow?
Timer.scheduledTimer(withTimeInterval: 0.1, repeats: true) { _ in
  if let phase = try? String(contentsOf: out.appendingPathExtension("phase"), encoding: .utf8),
    phase != probe.phase
  {
    switch phase {
    case "secureFocus": _ = window.makeFirstResponder(secret)
    case "inputFocus": _ = window.makeFirstResponder(probe.field)
    case "renamed": apply.title = "Different Action"
    case "overlap":
      let sibling = NSWindow(
        contentRect: window.contentRect(forFrameRect: window.frame),
        styleMask: window.styleMask, backing: .buffered, defer: false)
      sibling.isReleasedWhenClosed = false
      sibling.title = "CUA Other Window"
      sibling.setFrame(window.frame, display: true)
      sibling.orderFrontRegardless()
      other = sibling
    case "minimized":
      // ScreenCaptureKit can still enumerate an ordered-out window. Retire
      // the overlap fixture before testing visibility of the restored target.
      other?.close()
      other = nil
      window.miniaturize(nil)
    case "disabled":
      apply.isEnabled = false
      probe.scroll.setAccessibilityEnabled(false)
    default: break
    }
    probe.phase = phase
  }
  probe.publish()
}
app.run()
