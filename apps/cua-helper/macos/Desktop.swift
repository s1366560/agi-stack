import AppKit
import ApplicationServices
import ScreenCaptureKit

func capabilities() -> Object {
  let ax = AXIsProcessTrusted()
  let screen = CGPreflightScreenCaptureAccess()
  let status = DesktopStatus.current
  var methods = [
    "getCapabilities", "listApps", "findApps", "getApp", "getHeldInputs", "releaseHeldInputs",
  ]
  if ax {
    methods += [
      "listWindows", "show", "getState", "listActions", "performAction", "invoke", "click", "setValue",
      "selectText", "typeText", "scroll", "getInputCapabilities",
    ]
    if screen { methods += ["screenshot", "getText"] }
    if CGPreflightPostEventAccess() {
      methods += ["pressKey", "sendKeyEvent"]
      if screen { methods += ["mouseMove", "toggleMouse", "drag"] }
    }
  }
  var result: Object = [
    "protocol_version": version, "platform": "darwin", "methods": methods,
    "accessibility": ax, "screenRecording": screen, "captureAvailable": screen && ax && status == .ready,
    "launchIfNeeded": true, "expectedField": true, "rendererAccessibility": true,
    "rootElementId": ax, "captureRegion": screen && ax,
    "keyboard": ax ? ["app", "window"] : [], "systemInput": false,
    "appLevelAccessibility": ax, "coordinateSpace": "screenshot",
    "responsibleProcess": [
      "name": ProcessInfo.processInfo.processName, "pid": getpid(),
      "parentPid": getppid(), "path": CommandLine.arguments[0],
    ] as Object,
  ]
  if status != .unavailable { result["desktopLocked"] = status == .locked }
  if status != .ready {
    result["recoveryGuidance"] = "Unlock the local desktop and check again."
  } else if !ax || !screen {
    result["recoveryGuidance"] =
      "In System Settings > Privacy & Security, enable the requested permission for the listed app. Return here to check again."
  }
  return result
}

@MainActor
private func permissionAction(_ method: String, _ params: Object) throws -> Object {
  guard let permission = params["permission"] as? String,
    ["accessibility", "screen_recording"].contains(permission)
  else { throw Failure("invalid_permission", "unknown permission") }
  let ax = permission == "accessibility"
  if method == "openSettings" {
    let pane = ax ? "Privacy_Accessibility" : "Privacy_ScreenCapture"
    guard let url = URL(string: "x-apple.systempreferences:com.apple.preference.security?" + pane),
      NSWorkspace.shared.open(url)
    else { throw Failure("open_failed", "cannot open privacy settings") }
    return ["opened": true]
  }
  if ax {
    let key = kAXTrustedCheckOptionPrompt.takeUnretainedValue() as String
    _ = AXIsProcessTrustedWithOptions([key: true] as CFDictionary)
  } else {
    _ = CGRequestScreenCaptureAccess()
  }
  return capabilities()
}

@MainActor
final class Session {
  let generation = UUID().uuidString
  private var targets = [String: Target]()
  private var selectionOrder = [String]()
  private let inputs = VirtualInput()

  func stop() {
    inputs.release()
    targets.removeAll()
    selectionOrder.removeAll()
  }

  private var running: [NSRunningApplication] {
    NSWorkspace.shared.runningApplications.filter {
      !$0.isTerminated && $0.activationPolicy == .regular && $0.bundleIdentifier != nil
    }
  }

  func dispatch(_ method: String, _ p: Object) async throws -> Any {
    if p["useSystemInput"] as? Bool == true {
      throw Failure("unsupported", "system input is unsupported")
    }
    if !["getCapabilities", "getHeldInputs", "releaseHeldInputs"].contains(method) {
      try DesktopStatus.current.requireReady()
    }
    switch method {
    case "getCapabilities": return capabilities()
    case "requestPermission", "openSettings": return try permissionAction(method, p)
    case "getActionSchema":
      throw Failure("unsupported", "this helper supports AXPress via invoke or click")
    case "getHeldInputs": return ["held": inputs.held.map { $0.info }]
    case "releaseHeldInputs":
      if let mouse = inputs.held.first(where: { $0.kind == "mouse" }) {
        for target in targets.values where target.directory.screenshot?.windowID == mouse.target.windowID {
          target.directory.screenshot = nil
        }
      }
      let released = inputs.release()
      guard inputs.held.isEmpty else {
        throw Failure("ax_write_failed", "could not verify release at the original window")
      }
      return ["released": released]
    case "applicationIcons":
      // Internal desktop settings request only. No file paths, persistent handles or prompts.
      let ids = Set(((p["ids"] as? [String]) ?? []).prefix(32))
      var icons = [String: String]()
      for app in running {
        guard let id = app.bundleIdentifier, ids.contains(id), let image = app.icon else { continue }
        let thumbnail = NSImage(size: NSSize(width: 40, height: 40))
        thumbnail.lockFocus()
        image.draw(in: NSRect(origin: .zero, size: thumbnail.size))
        thumbnail.unlockFocus()
        guard let data = thumbnail.tiffRepresentation, let bitmap = NSBitmapImageRep(data: data),
          let png = bitmap.representation(using: .png, properties: [:]), png.count < 12000
        else { continue }
        icons[id] = "data:image/png;base64," + png.base64EncodedString()
      }
      return icons
    case "listApps", "list_apps", "findApps":
      let query = p["query"] as? String ?? ""
      if method == "findApps", p["installed"] as? Bool == true {
        try InstalledApplication.checkID(query)
        let matches = running.filter { $0.bundleIdentifier == query }
        guard matches.count <= 1 else {
          throw Failure("app_ambiguous", "select one running application")
        }
        if matches.isEmpty {
          let installed = try InstalledApplication.lookup(query)
          return [["id": query, "bundleId": query, "name": installed.name,
            "identity": installed.identity, "isRunning": false] as Object]
        }
      }
      let apps: [Object] = running.compactMap { app in
        guard let id = app.bundleIdentifier else { return nil }
        if p["installed"] as? Bool == true && id != query { return nil }
        let name = app.localizedName ?? id
        guard
          query.isEmpty || id.localizedCaseInsensitiveContains(query)
            || name.localizedCaseInsensitiveContains(query)
        else { return nil }
        var row: Object = [
          "id": id, "bundleId": id, "name": name, "pid": app.processIdentifier, "isRunning": true,
        ]
        row["identity"] = InstalledApplication.runningIdentity(app)
        return row
      }
      if method == "list_apps" { return ["apps": apps] }
      return apps
    case "getApp", "getOrLaunchApp":
      guard let selector = p["selector"] as? String else {
        throw Failure("invalid_selector", "bundle ID required")
      }
      try InstalledApplication.checkID(selector)
      let matches = running.filter { $0.bundleIdentifier == selector }
      guard matches.count <= 1 else {
        throw Failure("app_ambiguous", "multiple running applications match this identifier")
      }
      let app: NSRunningApplication
      var launched = false
      var identity: String?
      if method == "getOrLaunchApp" {
        guard let expected = p["identity"] as? String, !expected.isEmpty,
          p["access"] as? String == "control", p["launchIfNeeded"] as? Bool == true
        else { throw Failure("invalid_selector", "verified launch identity required") }
        if let current = matches.first {
          guard InstalledApplication.runningIdentity(current) == expected else {
            throw Failure("target_access_denied", "running application changed")
          }
          app = current
        } else {
          let installed = try InstalledApplication.lookup(selector)
          (app, launched) = try await installed.open(expected: expected)
        }
        identity = expected
      } else {
        guard p["launchIfNeeded"] as? Bool != true, let current = matches.first else {
          throw Failure("app_unavailable", "no running instance selected")
        }
        app = current
        identity = InstalledApplication.runningIdentity(app)
        if let expected = p["identity"] as? String, expected != identity {
          throw Failure("target_access_denied", "running application changed")
        }
      }
      // A new QuickJS program selects the app again. Retire the oldest
      // handles without reusing identifiers or reviving revoked snapshots.
      var retired = selectionOrder.filter { targets[$0]?.app.isTerminated != false }
      selectionOrder.removeAll { retired.contains($0) }
      if selectionOrder.count >= 128 { retired.append(selectionOrder.removeFirst()) }
      for key in retired { targets.removeValue(forKey: key) }
      let handle = UUID().uuidString
      selectionOrder.append(handle)
      let directory =
        targets.values.first {
          !$0.app.isTerminated && $0.app.processIdentifier == app.processIdentifier
        }?.directory ?? WindowDirectory()
      let target = Target(app, directory: directory)
      targets[handle] = target
      let requested = p["access"] as? String == "control" && identity != nil
        && p["identity"] as? String == identity && target.requestRendererIfMissing()
      var selected: Object = [
        "appHandle": handle, "appId": selector, "appName": app.localizedName ?? selector,
        "pid": app.processIdentifier,
        "processStart": app.launchDate.map { String($0.timeIntervalSince1970.bitPattern) } ?? "",
        "retiredAppHandles": retired, "launched": launched, "rendererAccessibilityRequested": requested,
      ]
      selected["identity"] = identity
      return selected
    default:
      guard let handle = p["appHandle"] as? String, let target = targets[handle],
        !target.app.isTerminated
      else { throw Failure("invalid_app_handle", "select the application again") }
      guard AXIsProcessTrusted() else {
        throw Failure("accessibility_required", "Accessibility permission required")
      }
      let result = try await target.dispatch(method, p, inputs: inputs)
      if method == "screenshot" || method == "getText" || method == "getState" {
        try DesktopStatus.current.requireReady()
      }
      return result
    }
  }
}

// A screenshot never falls back to a display crop. Resolve exactly one same-process
// window by its AX frame, and fail closed for coincident or moving windows.
@MainActor
func capture(
  _ window: AXUIElement, windowID: String, frame: CGRect, app: NSRunningApplication,
  region: Any?, ocr: Bool
) async throws -> (Object, PressMap?) {
  guard CGPreflightScreenCaptureAccess() else {
    throw Failure("screen_recording_required", "Screen Recording permission required")
  }
  guard frame.width >= 1, frame.height >= 1 else {
    throw Failure("invalid_window", "window bounds unavailable")
  }
  do {
    let content = try await SCShareableContent.excludingDesktopWindows(
      true, onScreenWindowsOnly: false)
    let matches = content.windows.filter {
      $0.owningApplication?.processID == app.processIdentifier && $0.windowLayer == 0
        && $0.frame.integral == frame.integral
    }
    guard matches.count == 1, let selected = matches.first, selected.isOnScreen, !app.isTerminated,
      uniquelyVisible(window, frame, app.processIdentifier)
    else {
      throw Failure("ambiguous_window", "need a unique visible window")
    }
    let filter = SCContentFilter(desktopIndependentWindow: selected)
    let config = SCStreamConfiguration()
    config.showsCursor = false
    config.ignoreShadowsSingleWindow = true
    let scale = min(1, 1024 / max(frame.width, frame.height))
    config.width = max(1, Int(frame.width * scale))
    config.height = max(1, Int(frame.height * scale))
    let size = CGSize(width: config.width, height: config.height)
    let crop = try captureRegion(region, size: size)
    // Bind the actionable controls before capturing. A control introduced
    // after the screenshot must never become the target of a stale click.
    let map = PressMap(
      windowID, window, frame, size, app.processIdentifier, number: selected.windowID,
      collectControls: !ocr && region == nil)
    guard let before = map.protectedFrames else {
      throw Failure("ax_unavailable", "could not check this window for protected fields")
    }
    let captured = try await SCScreenshotManager.captureImage(
      contentFilter: filter, configuration: config)
    guard captured.width == config.width, captured.height == config.height,
      !app.isTerminated, uniquelyVisible(window, frame, app.processIdentifier),
      let after = PressMap.protectedFrames(window, app.processIdentifier)
    else {
      throw Failure("stale_window", "window changed during capture")
    }
    let image = try protectedCrop(captured, frame: frame, crop: crop, masks: before + after)
    if ocr {
      let result = try recognizeText(image, crop: crop, size: size)
      guard !app.isTerminated, uniquelyVisible(window, frame, app.processIdentifier) else {
        throw Failure("stale_window", "window changed during text recognition")
      }
      return (result, nil)
    }
    let bitmap = NSBitmapImageRep(cgImage: image)
    for quality in [0.82, 0.56, 0.32, 0.16] {
      if let jpeg = bitmap.representation(using: .jpeg, properties: [.compressionFactor: quality]),
        jpeg.count <= 45 * 1024
      {
        let result: Object = [
          "width": image.width, "height": image.height, "mimeType": "image/jpeg",
          "dataUrl": "data:image/jpeg;base64," + jpeg.base64EncodedString(),
        ]
        return (result, region == nil ? map : nil)
      }
    }
    throw Failure("screenshot_too_large", "image exceeds the inline output limit")
  } catch let error as Failure { throw error } catch {
    throw Failure("capture_failed", "ScreenCaptureKit failed to capture this window")
  }
}
