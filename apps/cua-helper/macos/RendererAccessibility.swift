import AppKit
import ApplicationServices

extension Target {
  // Chromium defers the renderer tree until an accessibility client connects.
  // Ask only the selected Electron process, once per directory, for a complete
  // shell-only window. A failed or partial scan cannot prove the tree is absent.
  func requestRendererIfMissing() -> Bool {
    guard electron, !directory.rendererRequested, !app.isTerminated, AXIsProcessTrusted(),
      let windows = attribute(root, kAXWindowsAttribute) as? [AXUIElement],
      windows.count == 1, let window = windows.first,
      attribute(root, "AXManualAccessibility") as? Bool != true
    else { return false }
    let children = kAXChildrenAttribute as CFString
    var remaining = 64
    func shellOnly(_ node: AXUIElement, depth: Int) -> Bool {
      guard remaining > 0, depth <= 12, belongs(node, app.processIdentifier),
        let role = attribute(node, kAXRoleAttribute) as? String, role != "AXWebArea"
      else { return false }
      remaining -= 1
      var count = 0
      let status = AXUIElementGetAttributeValueCount(node, children, &count)
      if status == .attributeUnsupported || status == .noValue { return true }
      guard status == .success, count <= remaining else { return false }
      if count == 0 { return true }
      var items: CFArray?
      guard AXUIElementCopyAttributeValues(node, children, 0, count, &items) == .success,
        let list = items as? [AXUIElement], list.count == count
      else { return false }
      return list.allSatisfy { shellOnly($0, depth: depth + 1) }
    }
    guard shellOnly(window, depth: 0), !app.isTerminated, DesktopStatus.current == .ready else {
      return false
    }
    directory.rendererRequested = true
    // The signal enables this process's accessibility bridge. It cannot grant
    // macOS permissions or send keyboard/mouse input. Verify via a new snapshot.
    _ = AXUIElementSetAttributeValue(root, "AXManualAccessibility" as CFString, kCFBooleanTrue)
    return true
  }
}
