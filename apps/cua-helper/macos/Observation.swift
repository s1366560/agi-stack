import AppKit
import ApplicationServices
import CryptoKit

// Optional AX fields can be absent. Transport errors are different: a partial
// read cannot establish that a sibling disappeared or that a label is unique.
private func readAttribute(_ el: AXUIElement, _ key: String, incomplete: inout Bool) -> CFTypeRef? {
  var value: CFTypeRef?
  switch AXUIElementCopyAttributeValue(el, key as CFString, &value) {
  case .success: return value
  case .attributeUnsupported, .noValue: return nil
  default:
    incomplete = true
    return nil
  }
}

// A retained AX reference may point to a reused view, even when its PID and
// containing window did not change. Retain no plaintext labels between calls.
struct ControlIdentity {
  let role: String
  let title: String?
  let description: String?
  private let identifier: String?
  private let descriptionUnavailable: Bool

  init?(_ element: AXUIElement) {
    var failed = false
    guard let role = readAttribute(element, kAXRoleAttribute, incomplete: &failed) as? String else {
      return nil
    }
    self.role = role
    title = readAttribute(element, kAXTitleAttribute, incomplete: &failed) as? String
    let identifier = readAttribute(element, kAXIdentifierAttribute, incomplete: &failed) as? String
    self.identifier = identifier
    if failed { return nil }

    // TextEdit reports AXError.failure for the optional AXDescription of its
    // identified document text area. Keep the failure distinct from an absent
    // description during revalidation. Secure subrole checks remain mandatory.
    var value: CFTypeRef?
    let status = AXUIElementCopyAttributeValue(element, kAXDescriptionAttribute as CFString, &value)
    switch status {
    case .success, .attributeUnsupported, .noValue:
      description = value as? String
      descriptionUnavailable = false
    case .failure where role == kAXTextAreaRole && identifier != nil:
      description = nil
      descriptionUnavailable = true
    default:
      return nil
    }
  }

  var digest: SHA256.Digest {
    var hash = SHA256()
    hash.update(data: Data([descriptionUnavailable ? 1 : 0]))
    let fields: [String?] = [role, title, description, identifier]
    for field in fields {
      if let field {
        hash.update(data: Data("\(field.utf8.count):".utf8))
        hash.update(data: Data(field.utf8))
      } else {
        hash.update(data: Data("-".utf8))
      }
    }
    return hash.finalize()
  }
}

struct Observation {
  let id = UUID().uuidString
  let windowID: String?
  let details: Bool
  let finder: Bool
  var items = [String: FinderSelection]()
  var elements = [String: AXUIElement]()
  var identities = [String: SHA256.Digest]()
  var values = [String: FieldValue]()
  var rows = [Object]()
  var lines = [String]()
  var truncated = false
  var reachedLimit = false
  var hasWebArea = false
  var visited = 0

  func revalidate(_ el: AXUIElement, key: String) throws {
    guard let prior = identities[key], let live = ControlIdentity(el), prior == live.digest else {
      throw Failure("stale_element", "control changed. Read getElements() again")
    }
  }

  func currentValue(_ el: AXUIElement, key: String) throws -> String {
    guard let current = attribute(el, kAXValueAttribute) as? String,
      values[key]?.matches(current) == true
    else { throw Failure("stale_element", "field changed or unavailable; inspect the current value") }
    return current
  }

  mutating func visit(
    _ el: AXUIElement, pid: pid_t, depth: Int, limit: Int, maxDepth: Int, parent: String? = nil
  ) {
    guard visited < limit, depth <= maxDepth else {
      truncated = true
      reachedLimit = true
      return
    }
    visited += 1
    guard belongs(el, pid) else {
      truncated = true
      return
    }
    let key = "el-\(id)-\(lines.count+1)"
    let indent = String(repeating: "  ", count: depth)
    var failed = false
    let subrole = readAttribute(el, kAXSubroleAttribute, incomplete: &failed) as? String
    guard !failed else {
      truncated = true
      return
    }
    if subrole == kAXSecureTextFieldSubrole {
      lines.append("\(indent)[\(key)] AXSecureTextField (redacted)")
      return
    }
    guard let identity = ControlIdentity(el) else {
      truncated = true
      return
    }
    elements[key] = el
    identities[key] = identity.digest
    let role = identity.role
    if role == "AXWebArea" { hasWebArea = true }
    let file = finder && windowID != nil && acceptsInput(el) ? FinderSelection(el, pid: pid) : nil
    if let file { items[key] = file }
    var editable = DarwinBoolean(false)
    let canSet =
      !finder && (role == kAXTextFieldRole || role == kAXTextAreaRole)
      && AXUIElementIsAttributeSettable(el, kAXValueAttribute as CFString, &editable) == .success
      && editable.boolValue
    var row: Object = ["elementId": key, "role": role, "canSetValue": canSet]
    if let parent { row["parentId"] = parent }
    let value = readAttribute(el, kAXValueAttribute, incomplete: &truncated)
    if let text = value as? String { values[key] = FieldValue(text) }
    let fields: [(String, Any?)] = [
      ("title", identity.title), ("description", identity.description),
      ("value", value),
    ]
    let text = fields.compactMap { name, v -> String? in
      if let s = v as? String {
        let prefix = s.prefix(256)
        let clipped = String(prefix)
        row[name] = clipped
        if prefix.endIndex != s.endIndex {
          row[name + "Truncated"] = true
          return clipped.debugDescription + " (\(name) truncated)"
        }
        return clipped.isEmpty ? nil : clipped.debugDescription
      }
      if let number = v as? NSNumber {
        row[name] = number
        return number.stringValue
      }
      return nil
    }.joined(separator: " ")
    if details {
      if let file {
        row["canSelect"] = true
        row["selected"] = file.selected
      }
      let supported = ControlActions(el, inWindow: windowID != nil)
      row["canPress"] = supported.names.contains(kAXPressAction)
      if supported.names.contains(kAXShowMenuAction) { row["canShowMenu"] = true }
      if windowID != nil && role == kAXScrollBarRole {
        row["orientation"] = supported.axis
        row["canIncrement"] = supported.names.contains(kAXIncrementAction)
        row["canDecrement"] = supported.names.contains(kAXDecrementAction)
      }
      rows.append(row)
    }
    let hint =
      file.map { " (selectItem, selected=\($0.selected))" }
      ?? (canSet ? " (editable via setValue)" : "")
    lines.append("\(indent)[\(key)] \(role) \(text)\(hint)")
    let attr = kAXChildrenAttribute as CFString
    var count = 0
    let status = AXUIElementGetAttributeValueCount(el, attr, &count)
    if status == .attributeUnsupported || status == .noValue { return }
    guard status == .success else {
      truncated = true
      return
    }
    guard count > 0 else { return }
    let requested = min(count, limit - visited)
    if requested < count || depth == maxDepth {
      reachedLimit = true
      truncated = true
    }
    var children: CFArray?
    guard requested > 0, depth < maxDepth,
      AXUIElementCopyAttributeValues(el, attr, 0, requested, &children) == .success,
      let list = children as? [AXUIElement], list.count == requested
    else {
      truncated = true
      return
    }
    for child in list {
      guard visited < limit else {
        truncated = true
        reachedLimit = true
        break
      }
      visit(child, pid: pid, depth: depth + 1, limit: limit, maxDepth: maxDepth, parent: key)
    }
  }
}
