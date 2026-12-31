import AppKit

func expectError(_ expected: String, _ action: () async throws -> Void) async throws {
  do {
    try await action()
    fatalError("unexpected success")
  } catch let failure as Failure {
    precondition(failure.kind == expected, failure.kind)
  }
}

@main
@MainActor
struct AccessProbe {
  static func main() async throws {
    let data: Object = [
      kCGSessionLoginDoneKey as String: true, kCGSessionOnConsoleKey as String: true,
      kCGSessionUserIDKey as String: getuid(),
    ]
    precondition(DesktopStatus(nil) == .unavailable)
    precondition(DesktopStatus(data) == .ready)
    precondition(
      DesktopStatus(data.merging(["CGSSessionScreenIsLocked": true]) { _, b in b }) == .locked)
    precondition(
      DesktopStatus(data.merging([kCGSessionOnConsoleKey as String: false]) { _, b in b })
        == .unavailable)
    precondition(
      DesktopStatus(data.merging(["CGSSessionScreenIsLocked": "unknown"]) { _, b in b })
        == .unavailable)
    precondition(
      DesktopStatus(data.merging([kCGSessionUserIDKey as String: getuid() + 1]) { _, b in b })
        == .unavailable)
    let original = FieldValue("draft")
    precondition(original.matches("draft"))
    precondition(!original.matches("new draft") && !original.matches(nil))
    precondition(!FieldValue(nil).matches(""))
    var delayed = ["", "", "模型", "模型"]
    let receipt = await textEffect(before: "", requested: "模型") { delayed.removeFirst() }
    precondition(receipt == "matched")
    let ignored = await textEffect(before: "模型", requested: "") { "模型" }
    precondition(ignored == "unchanged")
    let disappeared = await textEffect(before: "模型", requested: "") { nil }
    precondition(disappeared == "unverified")

    let dir = URL(fileURLWithPath: CommandLine.arguments[1], isDirectory: true)
    let id = CommandLine.arguments[2]
    let url = dir.appendingPathComponent("Cold.app")
    let ws = NSWorkspace.shared
    try await expectError("app_not_installed") {
      _ = try InstalledApplication.resolve(id, urls: [])
    }
    try await expectError("target_access_denied") {
      _ = try InstalledApplication.resolve("com.apple.systempreferences", urls: [url])
    }
    try await expectError("target_access_denied") {
      _ = try InstalledApplication.resolve("invalid.mismatch", urls: [url])
    }
    let copy = dir.appendingPathComponent("ColdCopy.app")
    try FileManager.default.copyItem(at: url, to: copy)
    try await expectError("app_ambiguous") {
      _ = try InstalledApplication.resolve(id, urls: [url, copy])
    }
    let app = try InstalledApplication.resolve(id, urls: [url, url])
    let front = ws.frontmostApplication?.processIdentifier
    try await expectError("target_access_denied") { _ = try await app.open(expected: "wrong") }
    let launches = {
      try FileManager.default.contentsOfDirectory(atPath: dir.path).filter {
        $0.hasPrefix("launched-")
      }
    }
    let before = try launches()
    precondition(before.isEmpty)
    let (first, started) = try await app.open(expected: app.identity)
    defer { try? Data().write(to: dir.appendingPathComponent("stop")) }
    let (second, restarted) = try await app.open(expected: app.identity)
    precondition(started && !restarted && first.processIdentifier == second.processIdentifier)
    precondition(ws.frontmostApplication?.processIdentifier == front)
    let after = try launches()
    precondition(after.count == 1)
    try Data().write(to: dir.appendingPathComponent("stop"))
    for _ in 0..<30 where !first.isTerminated { try await Task.sleep(for: .milliseconds(50)) }
    precondition(first.isTerminated)
    print("verified")
  }
}
