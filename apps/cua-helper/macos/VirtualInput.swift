import AppKit
import ApplicationServices

private let keys: [String: CGKeyCode] = [
  "a": 0, "s": 1, "d": 2, "f": 3, "h": 4, "g": 5, "z": 6, "x": 7,
  "c": 8, "v": 9, "b": 11, "q": 12, "w": 13, "e": 14, "r": 15, "y": 16,
  "t": 17, "1": 18, "2": 19, "3": 20, "4": 21, "6": 22, "5": 23, "9": 25,
  "7": 26, "8": 28, "0": 29, "o": 31, "u": 32, "i": 34, "p": 35, "l": 37,
  "j": 38, "k": 40, "n": 45, "m": 46, "Enter": 36, "Tab": 48, "Space": 49,
  "Backspace": 51, "Escape": 53, "Meta": 55, "Shift": 56, "Alt": 58, "Control": 59,
  "Insert": 114, "Home": 115, "PageUp": 116, "Delete": 117, "End": 119, "PageDown": 121,
  "ArrowLeft": 123, "ArrowRight": 124, "ArrowDown": 125, "ArrowUp": 126,
  "F1": 122, "F2": 120, "F3": 99, "F4": 118, "F5": 96, "F6": 97, "F7": 98,
  "F8": 100, "F9": 101, "F10": 109, "F11": 103, "F12": 111,
]

private let modifier: [String: CGEventFlags] = [
  "shift": .maskShift, "control": .maskControl, "alt": .maskAlternate, "meta": .maskCommand,
]

@MainActor
struct HeldInput {
  let target: InputDestination
  let number: CGWindowID
  let focus: AXUIElement?
  let frame: CGRect?
  let code: String
  var release: CGEvent
  var releasePoint: CGPoint? = nil
  var kind: String { focus == nil ? "mouse" : "key" }

  var info: Object {
    [
      "kind": kind, "code": code,
      "appHandle": target.appHandle, "windowId": target.windowID,
    ]
  }

  func valid() -> Bool {
    guard let live = try? target.checkedWindow(), live == number else { return false }
    if let focus {
      guard let current = try? target.focusedControl(), CFEqual(focus, current) else { return false }
    } else {
      guard let frame, let releasePoint, bounds(target.window) == frame, frame.contains(releasePoint),
        let masks = PressMap.protectedFrames(target.window, target.pid),
        !masks.contains(where: { $0.insetBy(dx: -1, dy: -1).contains(releasePoint) })
      else { return false }
    }
    return true
  }
}

// One private event source per session. Never read or augment the physical
// keyboard state. Events and recovery key-ups can only go to their original PID.
@MainActor
final class VirtualInput {
  let overlay = CursorOverlay()
  private(set) var held = [HeldInput]()
  private var partialReleaseCount = 0
  var lastMove: (generation: UUID, point: PointerLocation)?
  private let eventSource = CGEventSource(stateID: .privateState)

  init() {
    eventSource?.localEventsSuppressionInterval = 0
  }

  func source() throws -> CGEventSource {
    guard let eventSource else { throw Failure("unsupported", "event source unavailable") }
    return eventSource
  }

  func preflight(_ target: InputDestination) throws -> CGWindowID {
    try DesktopStatus.current.requireReady()
    let number = try target.checkedWindow()
    guard held.allSatisfy({
      $0.number == number && $0.target.matches(target) && $0.valid()
    }) else { throw Failure("invalid_window", "release existing input before changing target") }
    return number
  }

  func flags(_ p: Object, excluding: String? = nil) throws -> CGEventFlags {
    var result: CGEventFlags = []
    for item in held where item.kind == "key" && item.code != excluding {
      if let flag = modifier[item.code.lowercased()] { result.insert(flag) }
    }
    for key in p["modifiers"] as? [String] ?? [] {
      guard let flag = modifier[key] else { throw Failure("unsupported", "unknown modifier") }
      result.insert(flag)
    }
    return result
  }

  func down(_ event: CGEvent, input: HeldInput) {
    held.append(input)
    event.postToPid(input.target.pid)
  }

  func updateMouseRelease(_ index: Int, event: CGEvent, point: CGPoint) {
    held[index].release = event
    held[index].releasePoint = point
  }

  func up(_ index: Int, flags: CGEventFlags) throws {
    let item = held[index]
    guard item.valid() else {
      throw Failure("ax_write_failed", "input release cannot be confirmed for the original window")
    }
    item.release.flags = flags
    item.release.timestamp = DispatchTime.now().uptimeNanoseconds
    item.release.postToPid(item.target.pid)
    held.remove(at: index)
  }

  @discardableResult
  func release() -> Int {
    overlay.hide()
    lastMove = nil
    let count = held.count
    for index in held.indices.reversed() {
      let item = held[index]
      if item.target.app.isTerminated {
        held.remove(at: index)
        continue
      }
      try? up(index, flags: flags([:], excluding: item.code))
    }
    // A partial attempt has no receipt. Count its confirmed releases once
    // when the host can eventually confirm the entire cleanup.
    partialReleaseCount += count - held.count
    guard held.isEmpty else { return 0 }
    defer { partialReleaseCount = 0 }
    return partialReleaseCount
  }

  private func keyEvent(
    _ key: CGKeyCode, down: Bool, flags: CGEventFlags, isModifier: Bool = false
  ) throws -> CGEvent {
    guard let event = CGEvent(
      keyboardEventSource: try source(), virtualKey: key, keyDown: down)
    else { throw Failure("unsupported", "cannot create keyboard event") }
    event.flags = flags
    if isModifier { event.type = .flagsChanged }
    return event
  }

  func keyboard(_ method: String, _ p: Object, target: InputDestination) throws {
    let number = try preflight(target)
    let focus = try target.focusedControl()
    guard let name = p["key"] as? String, let key = keys[name] else {
      throw Failure("unsupported", "unsupported key")
    }
    let existing = held.firstIndex { $0.kind == "key" && $0.code == name }
    if method == "sendKeyEvent" && p["direction"] as? String == "up" {
      guard let existing else { throw Failure("unsupported", "key not held") }
      try up(existing, flags: flags([:], excluding: name))
      return
    }
    guard method == "pressKey" || p["direction"] as? String == "down",
      existing == nil, held.count < 16
    else { throw Failure("invalid_value", "invalid key direction or key already held") }
    let flag = modifier[name.lowercased()]
    let base = try flags(p)
    let press = try keyEvent(
      key, down: true, flags: base.union(flag ?? []), isModifier: flag != nil)
    let release = try keyEvent(key, down: false, flags: base, isModifier: flag != nil)
    if method == "pressKey" {
      // A Tab/Return keydown may itself change first responder. Post its
      // matching keyup immediately, in the same checked batch.
      press.postToPid(target.pid)
      release.postToPid(target.pid)
    } else {
      down(press, input: HeldInput(
        target: target, number: number, focus: focus, frame: nil, code: name, release: release))
    }
  }

  // Used only when AXSelectedText is unavailable before any AX write. A
  // failed or ambiguous AX mutation must never be repeated via keyboard.
  func text(_ text: String, target: InputDestination, focus: AXUIElement) throws {
    let number = try preflight(target)
    guard held.isEmpty, !text.isEmpty, text.utf16.count <= 4096, textRole(focus)
    else { throw Failure("unsupported", "select an editable field or use AX setValue") }
    var buffer = [UniChar]()
    var posted = false
    func flush() throws {
      guard !buffer.isEmpty else { return }
      try DesktopStatus.current.requireReady()
      guard try target.checkedWindow() == number, CFEqual(try target.focusedControl(), focus)
      else { throw Failure("no_focus", "keyboard focus changed") }
      let press = try keyEvent(0, down: true, flags: [])
      let release = try keyEvent(0, down: false, flags: [])
      for event in [press, release] {
        event.keyboardSetUnicodeString(stringLength: buffer.count, unicodeString: buffer)
        event.postToPid(target.pid)
      }
      posted = true
      buffer.removeAll(keepingCapacity: true)
    }
    do {
      // Keep surrogate pairs together within CoreGraphics' UTF-16 buffer.
      for scalar in text.unicodeScalars {
        if buffer.count + scalar.utf16.count > 20 { try flush() }
        buffer.append(contentsOf: scalar.utf16)
      }
      try flush()
    } catch {
      if posted { throw Failure("ax_write_failed", "text insertion may be incomplete") }
      throw error
    }
  }
}
