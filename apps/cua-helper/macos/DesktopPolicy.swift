import AppKit
import CryptoKit

typealias Object = [String: Any]

struct Failure: Error {
  let kind: String
  let detail: String
  init(_ kind: String, _ detail: String) {
    self.kind = kind
    self.detail = detail
  }
}

enum DesktopStatus {
  case ready, locked, unavailable

  static var current: Self {
    Self(CGSessionCopyCurrentDictionary() as? Object)
  }

  init(_ session: Object?) {
    guard let session, session[kCGSessionLoginDoneKey as String] as? Bool == true,
      session[kCGSessionOnConsoleKey as String] as? Bool == true,
      session[kCGSessionUserIDKey as String] as? uid_t == getuid()
    else {
      self = .unavailable
      return
    }
    // The WindowServer omits this key in an unlocked console session.
    guard let flag = session["CGSSessionScreenIsLocked"] else {
      self = .ready
      return
    }
    guard let locked = flag as? Bool else {
      self = .unavailable
      return
    }
    self = locked ? .locked : .ready
  }

  func requireReady() throws {
    switch self {
    case .ready: return
    case .locked: throw Failure("desktop_locked", "unlock the desktop before continuing")
    case .unavailable: throw Failure("desktop_unavailable", "cannot verify the active desktop")
    }
  }
}

// Never retain a user's editable plaintext in the observation cache. Bind writes
// to the whole observed value, including the suffix beyond any display limit.
struct FieldValue {
  private let digest: SHA256.Digest?
  init(_ text: String?) {
    digest = text.map { SHA256.hash(data: Data($0.utf8)) }
  }
  func matches(_ text: String?) -> Bool {
    guard let digest, let text else { return false }
    return digest == SHA256.hash(data: Data(text.utf8))
  }
}

// Chromium can acknowledge AXSetValue before React publishes the result.
// Re-read the same control only. Never send a second write or synthesize keys.
@MainActor
func textEffect(before: String, requested: String, read: () -> String?) async -> String {
  var last: String?
  for delay in [0, 25, 50, 100, 150] {
    if delay > 0 {
      do { try await Task.sleep(for: .milliseconds(delay)) } catch { return "unverified" }
    }
    guard let value = read() else { return "unverified" }
    if value != before && value != requested { return "unverified" }
    if value == requested && last == value {
      return before == requested ? "unchanged" : "matched"
    }
    last = value
  }
  return last == before ? "unchanged" : "unverified"
}
