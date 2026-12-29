// Independent native readback for the one disposable TextEdit document.
// No global input or screen capture. Only setup may change the AX value.
import AppKit
import ApplicationServices

private struct Failure: Error {
  let message: String
  init(_ message: String) { self.message = message }
}

private struct Command: Decodable {
  let id: Int
  let action: String
  let text: String?
}

private func attr(_ element: AXUIElement, _ name: String) -> CFTypeRef? {
  var value: CFTypeRef?
  guard AXUIElementCopyAttributeValue(element, name as CFString, &value) == .success else {
    return nil
  }
  return value
}

private func descendants(_ parent: AXUIElement, depth: Int) -> [AXUIElement] {
  guard depth > 0, let items = attr(parent, kAXChildrenAttribute) as? [AXUIElement] else {
    return []
  }
  return items.prefix(100).flatMap { [$0] + descendants($0, depth: depth - 1) }
}

private func unbox<T>(_ object: CFTypeRef?, _ type: AXValueType, _ result: inout T) -> Bool {
  guard let object, CFGetTypeID(object) == AXValueGetTypeID() else { return false }
  return withUnsafeMutablePointer(to: &result) { AXValueGetValue(object as! AXValue, type, $0) }
}

private struct Document {
  let window: AXUIElement
  let area: AXUIElement
  let title: String

  func textAndRange() throws -> (String, CFRange) {
    var range = CFRange(location: 0, length: 0)
    guard let text = attr(area, kAXValueAttribute) as? String, text.utf16.count < 4096,
      unbox(attr(area, kAXSelectedTextRangeAttribute), .cfRange, &range),
      range.location >= 0, range.length >= 0, range.location + range.length <= text.utf16.count
    else { throw Failure("Cannot read text and selection") }
    return (text, range)
  }

  func prepare(_ line: String) throws {
    guard (1...36).contains(line.utf8.count), line.utf8.allSatisfy({ (32...126).contains($0) }),
      AXUIElementSetAttributeValue(area, kAXValueAttribute as CFString, line as CFString) == .success
    else { throw Failure("Failed to prepare the text area") }
    var range = CFRange(location: line.utf16.count, length: 0)
    guard let boxed = AXValueCreate(.cfRange, &range),
      AXUIElementSetAttributeValue(area, kAXSelectedTextRangeAttribute as CFString, boxed) == .success
    else { throw Failure("Failed to prepare the selection") }
  }

  // AX and CUA both use a top-left screen origin. Include the full title
  // bar and use each actual glyph range, even with proportional fonts.
  func words(_ text: String) -> [[String: Any]] {
    var origin = CGPoint.zero
    var size = CGSize.zero
    guard unbox(attr(window, kAXPositionAttribute), .cgPoint, &origin),
      unbox(attr(window, kAXSizeAttribute), .cgSize, &size),
      size.width > 1, size.height > 1
    else { return [] }
    let frame = CGRect(origin: origin, size: size)
    let pieces = text.split(whereSeparator: { $0.isWhitespace })
    guard pieces.count <= 40 else { return [] }
    var result = [[String: Any]]()
    for piece in pieces {
      let offsets = NSRange(piece.startIndex..<piece.endIndex, in: text)
      var range = CFRange(location: offsets.location, length: offsets.length)
      var value: CFTypeRef?
      var bounds = CGRect.zero
      guard let boxed = AXValueCreate(.cfRange, &range),
        AXUIElementCopyParameterizedAttributeValue(
          area, kAXBoundsForRangeParameterizedAttribute as CFString, boxed, &value
        ) == .success, unbox(value, .cgRect, &bounds),
        !bounds.isEmpty, frame.contains(bounds)
      else { return [] }
      let x = (bounds.midX - frame.minX) * 999 / (size.width - 1)
      let y = (bounds.midY - frame.minY) * 999 / (size.height - 1)
      guard (0...999).contains(x), (0...999).contains(y) else { return [] }
      result.append(["word": String(piece), "x": Int(x.rounded()), "y": Int(y.rounded())])
    }
    return result
  }
}

@MainActor
private final class Monitor {
  let file: URL
  let bundle = URL(fileURLWithPath: "/System/Applications/TextEdit.app")
  let identifier = "com.apple.TextEdit"
  var app: NSRunningApplication?
  var previous: NSRunningApplication?
  var round = 0
  var initialPointer = CGPoint.zero
  var initialPID: pid_t = 0
  var interference = false
  var sampling = false

  init(_ file: URL) { self.file = file }

  var foreground: pid_t {
    NSWorkspace.shared.frontmostApplication?.processIdentifier ?? 0
  }

  func sample() {
    if sampling && (foreground != initialPID || NSEvent.mouseLocation != initialPointer) {
      interference = true
    }
  }

  func document() throws -> Document {
    guard let app, !app.isTerminated, app.bundleIdentifier == identifier,
      app.bundleURL?.path == bundle.path,
      NSRunningApplication.runningApplications(withBundleIdentifier: identifier).count == 1
    else { throw Failure("TextEdit process changed") }
    let root = AXUIElementCreateApplication(app.processIdentifier)
    AXUIElementSetMessagingTimeout(root, 1)
    guard let windows = attr(root, kAXWindowsAttribute) as? [AXUIElement],
      windows.count == 1, let window = windows.first,
      let uri = attr(window, kAXDocumentAttribute) as? String,
      let url = URL(string: uri), url.isFileURL,
      url.resolvingSymlinksInPath().path == file.path,
      let title = attr(window, kAXTitleAttribute) as? String,
      title.contains(file.deletingPathExtension().lastPathComponent)
    else { throw Failure("Expected a unique TextEdit window for the test file") }
    let areas = descendants(window, depth: 12).filter {
      attr($0, kAXRoleAttribute) as? String == kAXTextAreaRole
    }
    guard areas.count == 1, let area = areas.first else {
      throw Failure("Expected one TextEdit text area")
    }
    return Document(window: window, area: area, title: title)
  }

  // Keep the first line unobscured. Resize only this run's private Electron
  // profile, before launching TextEdit or sampling the user's focus.
  func arrangeDesktop() throws {
    let profile = file.deletingLastPathComponent().deletingLastPathComponent()
      .appendingPathComponent("electron").path
    guard FileManager.default.fileExists(atPath: profile + "/DevToolsActivePort"),
      let previous, previous.executableURL?.lastPathComponent == "Electron"
    else { return }
    let process = Process()
    let output = Pipe()
    process.executableURL = URL(fileURLWithPath: "/bin/ps")
    process.arguments = ["-ww", "-p", String(previous.processIdentifier), "-o", "command="]
    process.standardOutput = output
    try process.run()
    let data = output.fileHandleForReading.readDataToEndOfFile()
    process.waitUntilExit()
    guard process.terminationStatus == 0,
      String(decoding: data, as: UTF8.self).contains("--user-data-dir=" + profile)
    else { return }
    let application = AXUIElementCreateApplication(previous.processIdentifier)
    guard let window = attr(application, kAXFocusedWindowAttribute) else { return }
    let target = window as! AXUIElement
    var size = CGSize(width: 960, height: 620)
    var origin = CGPoint(x: 0, y: 112)
    guard let dimensions = AXValueCreate(.cgSize, &size),
      let point = AXValueCreate(.cgPoint, &origin),
      AXUIElementSetAttributeValue(target, kAXSizeAttribute as CFString, dimensions) == .success,
      AXUIElementSetAttributeValue(target, kAXPositionAttribute as CFString, point) == .success
    else { throw Failure("Cannot arrange temporary Electron window") }
  }

  func launch() async throws -> [String: Any] {
    guard app == nil, AXIsProcessTrusted(),
      NSRunningApplication.runningApplications(withBundleIdentifier: identifier).isEmpty
    else { throw Failure("Requires Accessibility permission and no preexisting TextEdit session") }
    previous = NSWorkspace.shared.frontmostApplication
    try arrangeDesktop()
    let config = NSWorkspace.OpenConfiguration()
    config.activates = false
    config.promptsUserIfNeeded = false
    config.addsToRecentItems = false
    config.createsNewApplicationInstance = true
    config.arguments = ["-ApplePersistenceIgnoreState", "YES"]
    let launched = try await NSWorkspace.shared.open([file], withApplicationAt: bundle, configuration: config)
    app = launched
    for _ in 0..<100 {
      if let doc = try? document(), let (text, _) = try? doc.textAndRange(), text == "CUA" {
        return ["pid": launched.processIdentifier, "title": doc.title]
      }
      try await Task.sleep(for: .milliseconds(100))
    }
    _ = try document()
    throw Failure("TextEdit did not open the initial text")
  }

  func prepare(_ line: String) async throws {
    guard let app else { throw Failure("Missing TextEdit process") }
    sampling = false
    let front = NSWorkspace.shared.frontmostApplication
    let expected = front?.processIdentifier == app.processIdentifier ? previous : front
    let doc = try document()
    if round == 0, let screen = NSScreen.screens.first {
      // Public AX coordinates have their origin at the top left. Keep the
      // editor's first line in the strip left clear by the desktop setup.
      let visible = screen.visibleFrame
      var origin = CGPoint(x: visible.minX + 2, y: screen.frame.maxY - visible.maxY + 2)
      guard let position = AXValueCreate(.cgPoint, &origin),
        AXUIElementSetAttributeValue(doc.window, kAXPositionAttribute as CFString, position) == .success
      else { throw Failure("Cannot position the TextEdit test window") }
    }
    let root = AXUIElementCreateApplication(app.processIdentifier)
    if attr(root, kAXFocusedUIElementAttribute) == nil {
      _ = AXUIElementSetAttributeValue(doc.area, kAXFocusedAttribute as CFString, kCFBooleanTrue)
    }
    try doc.prepare(line)
    try await Task.sleep(for: .milliseconds(150))
    if foreground == app.processIdentifier || foreground == 0 {
      let backup = NSRunningApplication.runningApplications(withBundleIdentifier: "com.apple.finder").first
      _ = (expected ?? previous ?? backup)?.activate(options: [])
    }
    for _ in 0..<50 {
      if foreground > 0 && foreground != app.processIdentifier,
        expected == nil || expected?.processIdentifier == foreground,
        let (text, range) = try? document().textAndRange(),
        text == line, range.location == text.utf16.count, range.length == 0 {
        initialPID = foreground
        initialPointer = NSEvent.mouseLocation
        interference = false
        sampling = true
        round += 1
        return
      }
      try await Task.sleep(for: .milliseconds(50))
    }
    throw Failure("TextEdit could not establish the background line and caret")
  }

  func observe() throws -> [String: Any] {
    guard let app, sampling else { throw Failure("No active TextEdit round") }
    sample()
    let doc = try document()
    let (text, range) = try doc.textAndRange()
    let words = doc.words(text)
    sample()
    let point = NSEvent.mouseLocation
    return [
      "pid": app.processIdentifier, "text": text, "round": round, "foreground": foreground,
      "pointerX": point.x, "pointerY": point.y, "interference": interference,
      "selectionStart": range.location, "selectionEnd": range.location + range.length, "words": words,
    ]
  }

  func close() async throws {
    sampling = false
    guard let app, !app.isTerminated else { return }
    // Only our new instance with a single verified temporary document can
    // be retired. Avoid triggering a save dialog for a discarded test file.
    _ = try document()
    guard app.forceTerminate() else { throw Failure("TextEdit termination failed") }
    for _ in 0..<50 {
      if app.isTerminated { return }
      try await Task.sleep(for: .milliseconds(50))
    }
    throw Failure("TextEdit did not terminate")
  }
}

@main @MainActor
private enum RealMac {
  static func main() async {
    guard CommandLine.arguments.count == 2 else { return }
    let file = URL(fileURLWithPath: CommandLine.arguments[1]).resolvingSymlinksInPath()
    guard file.lastPathComponent.hasPrefix("CUA-"), file.pathExtension == "txt",
      file.deletingLastPathComponent().lastPathComponent.hasPrefix("textedit-") else { return }
    let monitor = Monitor(file)
    let dir = file.deletingLastPathComponent()
    let input = dir.appendingPathComponent("command.json")
    let output = dir.appendingPathComponent("state.json")
    var last = 0
    while getppid() != 1 {
      monitor.sample()
      if let data = try? Data(contentsOf: input),
        let command = try? JSONDecoder().decode(Command.self, from: data), command.id > last {
        last = command.id
        var reply: [String: Any] = [:]
        do {
          switch command.action {
          case "open": reply = try await monitor.launch()
          case "prepare":
            try await monitor.prepare(command.text ?? "")
            reply = try monitor.observe()
          case "read": reply = try monitor.observe()
          case "close": try await monitor.close()
          default: throw Failure("Unknown TextEdit command")
          }
        } catch let error as Failure {
          reply = ["error": error.message]
        } catch {
          reply = ["error": "TextEdit setup failed"]
        }
        reply["id"] = last
        guard let bytes = try? JSONSerialization.data(withJSONObject: reply),
          (try? bytes.write(to: output, options: .atomic)) != nil else { break }
        if command.action == "close" { return }
      }
      try? await Task.sleep(for: .milliseconds(25))
    }
    try? await monitor.close()
  }
}
