import AppKit
import CryptoKit
import Security

// A selector is an exact bundle identifier. Never accept a path, argument,
// environment override, URL event or activation option from an automation call.
struct InstalledApplication {
  let id: String
  let url: URL
  let identity: String
  let name: String

  static func checkID(_ id: String) throws {
    guard id.utf8.count <= 255, id.contains("."),
      id.split(separator: ".", omittingEmptySubsequences: false).allSatisfy({
        !$0.isEmpty
          && $0.utf8.allSatisfy {
            (48...57).contains($0) || (65...90).contains($0) || (97...122).contains($0) || $0 == 45
          }
      })
    else { throw Failure("invalid_selector", "an exact application identifier is required") }
    if ["com.apple.keychainaccess", "com.apple.passwords", "com.apple.systempreferences"]
      .contains(id.lowercased())
    {
      throw Failure("target_access_denied", "protected application")
    }
  }

  // Pin the designated requirement for Apple-authorized publishers across
  // upgrades. Local ad-hoc builds are pinned to the actual signed code hash.
  private static func identity(_ code: SecStaticCode, id: String) -> String? {
    var signing: CFDictionary?
    var anchor: SecRequirement?
    let flags = SecCSFlags(rawValue: kSecCSSigningInformation)
    guard SecCodeCopySigningInformation(code, flags, &signing) == errSecSuccess,
      let info = signing as? Object, info[kSecCodeInfoIdentifier as String] as? String == id,
      SecRequirementCreateWithString("anchor apple" as CFString, [], &anchor)
        == errSecSuccess,
      let anchor
    else { return nil }
    let team = info[kSecCodeInfoTeamIdentifier as String] as? String
    let publisher: String?
    if SecStaticCodeCheckValidity(code, SecCSFlags(rawValue: kSecCSBasicValidateOnly), anchor)
      == errSecSuccess
    {
      publisher = "apple:" + (team ?? "")
    } else if let team, !team.isEmpty,
      team.utf8.allSatisfy({
        (48...57).contains($0) || (65...90).contains($0)
      })
    {
      var developer: SecRequirement?
      let rule = "anchor apple generic and certificate leaf[subject.OU] = \"\(team)\""
      guard SecRequirementCreateWithString(rule as CFString, [], &developer) == errSecSuccess,
        let developer,
        SecStaticCodeCheckValidity(code, SecCSFlags(rawValue: kSecCSBasicValidateOnly), developer)
          == errSecSuccess
      else { return nil }
      publisher = "team:" + team
    } else {
      publisher = nil
    }
    var data = Data(id.utf8)
    if let publisher {
      var requirement: SecRequirement?
      var bytes: CFData?
      guard SecCodeCopyDesignatedRequirement(code, [], &requirement) == errSecSuccess,
        let requirement, SecRequirementCopyData(requirement, [], &bytes) == errSecSuccess, let bytes
      else { return nil }
      data.append(1)
      data.append(Data(publisher.utf8))
      data.append(0)
      data.append(bytes as Data)
    } else {
      guard let hash = info[kSecCodeInfoUnique as String] as? Data else { return nil }
      data.append(0)
      data.append(hash)
    }
    return SHA256.hash(data: data).map { String(format: "%02x", $0) }.joined()
  }

  static func runningIdentity(_ app: NSRunningApplication) -> String? {
    var guest: SecCode?
    var code: SecStaticCode?
    let attrs = [kSecGuestAttributePid as String: app.processIdentifier] as CFDictionary
    guard let id = app.bundleIdentifier, !app.isTerminated,
      SecCodeCopyGuestWithAttributes(nil, attrs, [], &guest) == errSecSuccess, let guest,
      SecCodeCheckValidity(guest, [], nil) == errSecSuccess,
      SecCodeCopyStaticCode(guest, [], &code) == errSecSuccess, let code
    else { return nil }
    return identity(code, id: id)
  }

  static func resolve(_ id: String, urls: [URL]) throws -> Self {
    try checkID(id)
    let locations = Set(urls.map { $0.resolvingSymlinksInPath().standardizedFileURL })
    guard let url = locations.first else {
      throw Failure("app_not_installed", "no installed application registered with this ID")
    }
    guard locations.count == 1 else {
      throw Failure("app_ambiguous", "more than one installed application has this ID")
    }
    var code: SecStaticCode?
    guard url.isFileURL, url.pathExtension == "app", let bundle = Bundle(url: url),
      bundle.bundleIdentifier == id,
      bundle.object(forInfoDictionaryKey: "CFBundlePackageType") as? String == "APPL",
      let executable = bundle.executableURL?.resolvingSymlinksInPath(),
      executable.deletingLastPathComponent().path
        == url.appendingPathComponent("Contents/MacOS").path,
      SecStaticCodeCreateWithPath(url as CFURL, [], &code) == errSecSuccess, let code,
      SecStaticCodeCheckValidity(code, SecCSFlags(rawValue: kSecCSStrictValidate), nil)
        == errSecSuccess,
      let identity = identity(code, id: id)
    else {
      throw Failure("target_access_denied", "installed application identity cannot be verified")
    }
    let name =
      (bundle.object(forInfoDictionaryKey: "CFBundleDisplayName") as? String)
      ?? (bundle.object(forInfoDictionaryKey: "CFBundleName") as? String) ?? id
    return Self(id: id, url: url, identity: identity, name: name)
  }

  @MainActor
  static func lookup(_ id: String) throws -> Self {
    try checkID(id)
    return try resolve(id, urls: NSWorkspace.shared.urlsForApplications(withBundleIdentifier: id))
  }

  @MainActor
  func open(expected: String) async throws -> (NSRunningApplication, Bool) {
    guard identity == expected else { throw Failure("target_access_denied", "application changed") }
    try DesktopStatus.current.requireReady()
    func matches(_ app: NSRunningApplication) -> Bool {
      app.bundleIdentifier == id && app.bundleURL?.resolvingSymlinksInPath().path == url.path
        && !app.isTerminated && app.activationPolicy == .regular && app.launchDate != nil
        && Self.runningIdentity(app) == identity
    }
    let running = NSRunningApplication.runningApplications(withBundleIdentifier: id)
    if let app = running.first {
      guard running.count == 1 else {
        throw Failure("app_ambiguous", "multiple running applications")
      }
      guard matches(app) else {
        throw Failure("target_access_denied", "running application changed")
      }
      return (app, false)
    }
    let options = NSWorkspace.OpenConfiguration()
    options.activates = false
    options.createsNewApplicationInstance = false
    options.allowsRunningApplicationSubstitution = false
    options.promptsUserIfNeeded = false
    options.addsToRecentItems = false
    // From the first launch request on, errors are uncertain effects, never
    // safe rejections. Subsequent attempts must start with a read-only check.
    let uncertain = Failure(
      "launch_unconfirmed", "launch unconfirmed; check running apps before continuing")
    guard let app = try? await NSWorkspace.shared.openApplication(at: url, configuration: options)
    else { throw uncertain }
    for _ in 0..<40 where !app.isFinishedLaunching && !app.isTerminated {
      do { try await Task.sleep(for: .milliseconds(50)) } catch { throw uncertain }
    }
    let current = NSRunningApplication.runningApplications(withBundleIdentifier: id)
    guard DesktopStatus.current == .ready, current.count == 1,
      current.first?.processIdentifier == app.processIdentifier, app.isFinishedLaunching,
      matches(app)
    else { throw uncertain }
    return (app, true)
  }
}
