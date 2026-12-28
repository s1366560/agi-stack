import AppKit
import ApplicationServices
import CryptoKit

struct PointerLocation {
  let pixel: CGPoint
  let global: CGPoint
}

// Full-window captures grant one short-lived gesture in the captured window.
// A region or OCR operation never yields a coordinate reference.
struct PressMap {
  let generation = UUID()
  let windowID: String
  let number: CGWindowID
  private let window: AXUIElement
  private let identity: SHA256.Digest?
  let frame: CGRect
  let pixels: CGSize
  let pid: pid_t
  private let created = ContinuousClock.now
  private let scan: Scan?

  private struct Scan {
    var controls: [Control]?
    var protected = [CGRect]()
    var disabled = [CGRect]()
  }

  var protectedFrames: [CGRect]? { scan?.protected }

  static func protectedFrames(_ win: AXUIElement, _ pid: pid_t) -> [CGRect]? {
    collect(win, pid, collectControls: false)?.protected
  }

  private struct Control {
    let element: AXUIElement
    let rect: CGRect
    let identity: SHA256.Digest
  }

  init(
    _ id: String, _ win: AXUIElement, _ frame: CGRect, _ pixels: CGSize, _ pid: pid_t,
    number: CGWindowID, collectControls: Bool
  ) {
    self.windowID = id
    self.window = win
    self.identity = ControlIdentity(win)?.digest
    self.number = number
    self.frame = frame
    self.pixels = pixels
    self.pid = pid
    self.scan = Self.collect(win, pid, collectControls: collectControls)
  }

  private static func collect(
    _ win: AXUIElement, _ pid: pid_t, collectControls: Bool = true
  ) -> Scan? {
    var result = Scan(controls: collectControls ? [] : nil)
    // Dense trees may still be readable without yielding a reliable click map.
    // Keep the previous 500-node action budget separate from redaction.
    var remaining = 1500
    func walk(_ el: AXUIElement, _ depth: Int) -> Bool {
      guard remaining > 0, depth <= 30, belongs(el, pid) else { return false }
      remaining -= 1
      if remaining < 1000 { result.controls = nil }
      if secure(el) {
        guard let rect = bounds(el), !rect.isEmpty else { return false }
        result.protected.append(rect)
        return true
      }
      if result.controls != nil, !acceptsInput(el) {
        if let rect = bounds(el) { result.disabled.append(rect) }
        else { result.controls = nil }
      } else if result.controls != nil, ControlActions(el).names.contains(kAXPressAction) {
        if let rect = bounds(el), let identity = ControlIdentity(el) {
          result.controls?.append(Control(element: el, rect: rect, identity: identity.digest))
        } else {
          result.controls = nil
        }
      }
      var count = 0
      let key = kAXChildrenAttribute as CFString
      let status = AXUIElementGetAttributeValueCount(el, key, &count)
      if status == .attributeUnsupported || status == .noValue { return true }
      guard status == .success, count <= remaining else { return false }
      if count == 0 { return true }
      var children: CFArray?
      guard AXUIElementCopyAttributeValues(el, key, 0, count, &children) == .success,
        let list = children as? [AXUIElement], list.count == count
      else { return false }
      return list.allSatisfy { walk($0, depth + 1) }
    }
    return walk(win, 0) ? result : nil
  }

  func validate(_ win: AXUIElement) throws {
    guard CGPreflightScreenCaptureAccess(), CFEqual(win, window),
      uniquelyVisible(win, frame, pid), let identity,
      ControlIdentity(win)?.digest == identity, created.duration(to: .now) < .seconds(30)
    else { throw Failure("stale_window", "capture a fresh screenshot") }
  }

  func point(_ p: Object, xKey: String = "x", yKey: String = "y") throws -> PointerLocation {
    guard var x = p[xKey] as? Double, var y = p[yKey] as? Double else {
      throw Failure("invalid_point", "coordinates required")
    }
    if p["relative"] as? Bool == true {
      guard (0...999).contains(x), (0...999).contains(y) else {
        throw Failure("out_of_bounds", "relative coordinates must be in 0...999")
      }
      x = x * (pixels.width - 1) / 999
      y = y * (pixels.height - 1) / 999
    }
    return try location(CGPoint(x: x, y: y))
  }

  func center(_ rect: CGRect) throws -> PointerLocation {
    try location(CGPoint(
      x: (rect.midX - frame.minX) * pixels.width / frame.width,
      y: (rect.midY - frame.minY) * pixels.height / frame.height))
  }

  private func location(_ pixel: CGPoint) throws -> PointerLocation {
    guard pixel.x >= 0, pixel.x < pixels.width, pixel.y >= 0, pixel.y < pixels.height else {
      throw Failure("out_of_bounds", "point outside screenshot")
    }
    let global = CGPoint(
      x: frame.minX + pixel.x * frame.width / pixels.width,
      y: frame.minY + pixel.y * frame.height / pixels.height)
    return PointerLocation(pixel: pixel, global: global)
  }

  // An empty hit is a canvas candidate. Multiple AX actions, redaction, failed
  // reads, or a replaced action never fall through to event dispatch.
  func resolve(_ win: AXUIElement, _ point: CGPoint, from: CGPoint? = nil) throws -> AXUIElement? {
    try validate(win)
    func hit(_ state: Scan?) throws -> Control? {
      guard let state, !state.disabled.contains(where: { $0.contains(point) }),
        let hits = state.controls?.filter({ $0.rect.contains(point) }),
        hits.count <= 1 else {
        throw Failure("ambiguous_hit", "cannot establish a unique target")
      }
      for masked in state.protected {
        let protected = masked.insetBy(dx: -1, dy: -1)
        // Conservative rectangle for a drag. Do not traverse secure controls.
        let start = from ?? point
        let area = CGRect(origin: point, size: CGSize(width: 1, height: 1))
          .union(CGRect(origin: start, size: CGSize(width: 1, height: 1)))
        guard !area.intersects(protected) else {
          throw Failure("ambiguous_hit", "protected region")
        }
      }
      return hits.first
    }
    let old = try hit(scan)
    let live = try hit(Self.collect(win, pid))
    guard bounds(win) == frame else { throw Failure("stale_window", "window moved") }
    if old == nil && live == nil { return nil }
    guard let old, let live, CFEqual(live.element, old.element), live.rect == old.rect,
      live.identity == old.identity
    else { throw Failure("stale_window", "the control moved or changed") }
    return live.element
  }
}
