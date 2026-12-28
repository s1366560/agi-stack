import AppKit
import ApplicationServices

private enum Button: String {
  case left, right, middle

  var events: (button: CGMouseButton, down: CGEventType, drag: CGEventType, up: CGEventType) {
    switch self {
    case .left: return (.left, .leftMouseDown, .leftMouseDragged, .leftMouseUp)
    case .right: return (.right, .rightMouseDown, .rightMouseDragged, .rightMouseUp)
    case .middle: return (.center, .otherMouseDown, .otherMouseDragged, .otherMouseUp)
    }
  }
}

func plainClick(_ p: Object) -> Bool {
  (p["mouseButton"] as? String ?? "left") == "left" && (p["clickCount"] as? Int ?? 1) == 1
    && (p["holdMs"] as? Int ?? 0) == 0 && (p["modifiers"] as? [String] ?? []).isEmpty
}

extension VirtualInput {
  private func address(_ event: CGEvent, number: CGWindowID, flags: CGEventFlags) {
    event.flags = flags
    event.setIntegerValueField(.mouseEventWindowUnderMousePointer, value: Int64(number))
    event.setIntegerValueField(
      .mouseEventWindowUnderMousePointerThatCanHandleThisEvent, value: Int64(number))
  }

  private func mouse(
    _ type: CGEventType, button: Button, point: CGPoint, number: CGWindowID,
    flags: CGEventFlags, count: Int = 1
  ) throws -> CGEvent {
    guard let event = CGEvent(
      mouseEventSource: try source(), mouseType: type, mouseCursorPosition: point,
      mouseButton: button.events.button)
    else { throw Failure("unsupported", "cannot create pointer event") }
    address(event, number: number, flags: flags)
    event.setIntegerValueField(.mouseEventClickState, value: Int64(count))
    return event
  }

  private func wheel(
    _ p: Object, point: CGPoint, number: CGWindowID, flags: CGEventFlags
  ) throws -> CGEvent {
    let dx = p["deltaLinesX"] as? Double ?? 0
    let dy = p["deltaLinesY"] as? Double ?? 0
    guard abs(dx) <= 1000, abs(dy) <= 1000, let x = Int32(exactly: dx),
      let y = Int32(exactly: dy), x != 0 || y != 0,
      let event = CGEvent(
        scrollWheelEvent2Source: try source(), units: .line, wheelCount: 2,
        wheel1: -y, wheel2: -x, wheel3: 0)
    else { throw Failure("invalid_value", "use whole wheel deltas up to 1000 lines") }
    event.location = point
    address(event, number: number, flags: flags)
    return event
  }

  private func pressButton(
    _ button: Button, at point: CGPoint, target: InputDestination, number: CGWindowID,
    flags: CGEventFlags, count: Int = 1
  ) throws {
    guard let frame = bounds(target.window), frame.contains(point) else {
      throw Failure("stale_window", "window moved before pointer input")
    }
    let press = try mouse(
      button.events.down, button: button, point: point, number: number, flags: flags, count: count)
    let release = try mouse(
      button.events.up, button: button, point: point, number: number, flags: flags, count: count)
    down(press, input: HeldInput(
      target: target, number: number, focus: nil, frame: frame, code: button.rawValue, release: release))
  }

  private func drag(
    from start: CGPoint, to end: CGPoint, button: Button, target: InputDestination,
    map: PressMap, flags: CGEventFlags
  ) async throws {
    try pressButton(button, at: start, target: target, number: map.number, flags: flags)
    for step in 1...8 {
      try await Task.sleep(for: .milliseconds(12))
      let t = CGFloat(step) / 8
      let point = CGPoint(x: start.x + t * (end.x - start.x), y: start.y + t * (end.y - start.y))
      guard try target.checkedWindow() == map.number, bounds(target.window) == map.frame else {
        throw Failure("stale_window", "window changed during drag")
      }
      _ = try map.resolve(target.window, point, from: start)
      let event = try mouse(
        button.events.drag, button: button, point: point, number: map.number, flags: flags)
      held.last?.release.location = point
      event.postToPid(target.pid)
      _ = overlay.show(map.number, pid: map.pid, at: point, in: map.frame)
    }
    try up(held.count - 1, flags: flags)
  }

  private func receipt(_ point: PointerLocation, _ map: PressMap) -> Object {
    [
      "dispatched": true, "systemPointerMoved": false, "effect": "unverified",
      "virtualCursor": [
        "x": point.pixel.x, "y": point.pixel.y, "width": map.pixels.width, "height": map.pixels.height,
      ],
      "overlayVisible": overlay.show(map.number, pid: map.pid, at: point.global, in: map.frame),
    ]
  }

  func pointer(
    _ method: String, _ p: Object, target: InputDestination, map: PressMap,
    elementTarget: AXUIElement?, axPress: (AXUIElement) throws -> Void
  ) async throws -> Object {
    let index = held.firstIndex { $0.kind == "mouse" }
    let previous = lastMove?.generation == map.generation ? lastMove?.point : nil
    let point: PointerLocation
    var start: CGPoint?
    if let elementTarget {
      guard let rect = bounds(elementTarget), acceptsInput(elementTarget), !rect.isEmpty else {
        throw Failure("invalid_element", "cannot determine control location")
      }
      point = try map.center(rect)
    } else if method == "drag" {
      start = try map.point(p, xKey: "fromX", yKey: "fromY").global
      point = try map.point(p, xKey: "toX", yKey: "toY")
    } else if method == "toggleMouse" || (method == "scroll" && p["x"] == nil && p["y"] == nil) {
      guard let previous else { throw Failure("invalid_point", "move within this screenshot first") }
      point = previous
    } else {
      point = try map.point(p)
    }
    if index != nil {
      guard let previous, method == "mouseMove" || method == "toggleMouse" else {
        throw Failure("invalid_value", "complete the current drag first")
      }
      start = previous.global
    }
    let action = try map.resolve(target.window, point.global, from: start)
    if let elementTarget, let action, !CFEqual(elementTarget, action) {
      throw Failure("ambiguous_hit", "another control occupies the selected element")
    }
    if method == "click", plainClick(p), held.isEmpty, let action {
      try axPress(action)
      return receipt(point, map)
    }
    if let start, method == "drag" { _ = try map.resolve(target.window, start) }
    guard CGPreflightScreenCaptureAccess(), try preflight(target) == map.number,
      bounds(target.window) == map.frame,
      let button = Button(rawValue: p["mouseButton"] as? String ?? "left")
    else { throw Failure("stale_window", "capture and verify this window again") }
    let flags = try flags(p)
    switch method {
    case "mouseMove":
      let dragging = index.flatMap { Button(rawValue: held[$0].code) }
      let event = try mouse(
        dragging?.events.drag ?? .mouseMoved, button: dragging ?? .left, point: point.global,
        number: map.number, flags: flags, count: dragging == nil ? 0 : 1)
      if let index { held[index].release.location = point.global }
      event.postToPid(target.pid)
      lastMove = (map.generation, point)
    case "scroll":
      let event = try wheel(p, point: point.global, number: map.number, flags: flags)
      event.postToPid(target.pid)
    case "toggleMouse":
      if p["direction"] as? String == "down", index == nil {
        try pressButton(button, at: point.global, target: target, number: map.number, flags: flags)
      } else if p["direction"] as? String == "up", let index, held[index].code == button.rawValue {
        try up(index, flags: flags)
      } else {
        throw Failure("invalid_value", "button not held or already down")
      }
    case "click", "drag":
      let count = p["clickCount"] as? Int ?? 1
      let ms = p["holdMs"] as? Int ?? 0
      guard (1...3).contains(count), (0...5000).contains(ms), count == 1 || button == .left
      else { throw Failure("invalid_value", "invalid button count or duration") }
      var posted = false
      do {
        if let start {
          try await drag(
            from: start, to: point.global, button: button, target: target, map: map, flags: flags)
        } else {
          for ordinal in 1...count {
            if ordinal > 1 {
              _ = try map.resolve(target.window, point.global)
              guard try preflight(target) == map.number else {
                throw Failure("stale_window", "window changed during click")
              }
            }
            try pressButton(
              button, at: point.global, target: target, number: map.number, flags: flags,
              count: ordinal)
            posted = true
            if ms > 0 {
              _ = overlay.show(map.number, pid: map.pid, at: point.global, in: map.frame)
              try await Task.sleep(for: .milliseconds(ms))
            }
            try up(held.count - 1, flags: flags)
          }
        }
      } catch {
        if posted || held.contains(where: { $0.kind == "mouse" }) {
          if let pending = held.firstIndex(where: { $0.kind == "mouse" }) {
            try? up(pending, flags: flags)
          }
          throw Failure("ax_write_failed", "gesture may be incomplete. Recheck the target window")
        }
        throw error
      }
    default: throw Failure("unsupported", "unsupported pointer operation")
    }
    return receipt(point, map)
  }
}
