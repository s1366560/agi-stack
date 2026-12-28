// Standalone AppKit target for the background-input acceptance test.
// The task file changes the question. Only AppKit events and actual changes
// to the editor can produce an answer. No global event monitor or clipboard.
import AppKit

private enum Kind: String, Decodable {
  case left, middle, right, double, toggle, drag, scroll, key, shortcut, text

  var button: Int? {
    switch self {
    case .left, .double, .toggle, .drag: return 0
    case .right: return 1
    case .middle: return 2
    default: return nil
    }
  }
}

private struct Question: Decodable {
  let round: Int
  let kind: Kind
  let prompt: String
  let x, y, toX, toY: CGFloat?
  let key, code: String?

  // Screenshot coordinates include the title bar. AppKit uses a bottom-left
  // origin. The fixture stays below the helper's 1024-pixel downsample limit.
  func location(_ frame: NSRect, end: Bool = false) -> NSPoint? {
    guard let x = end ? toX : self.x, let y = end ? toY : self.y else { return nil }
    return NSPoint(
      x: x * (frame.width - 1) / 999,
      y: frame.height - y * (frame.height - 1) / 999)
  }
}

private struct Report: Encodable, Equatable {
  let pid: pid_t
  let round: Int
  let success: Bool
  let receipt: String
  let actions: Int
  let interference: Bool
  let foreground: pid_t
  let pointerX, pointerY: CGFloat
  let eventTrace: [String]
}

@MainActor
private final class Canvas: NSView {
  var receive: ((NSEvent) -> Void)?
  var targets = [NSPoint]() { didSet { needsDisplay = true } }

  override func acceptsFirstMouse(for event: NSEvent?) -> Bool { true }
  override var mouseDownCanMoveWindow: Bool { false }
  override func mouseDown(with event: NSEvent) { receive?(event) }
  override func mouseDragged(with event: NSEvent) { receive?(event) }
  override func mouseUp(with event: NSEvent) { receive?(event) }
  override func rightMouseDown(with event: NSEvent) { receive?(event) }
  override func rightMouseDragged(with event: NSEvent) { receive?(event) }
  override func rightMouseUp(with event: NSEvent) { receive?(event) }
  override func otherMouseDown(with event: NSEvent) { receive?(event) }
  override func otherMouseDragged(with event: NSEvent) { receive?(event) }
  override func otherMouseUp(with event: NSEvent) { receive?(event) }
  override func scrollWheel(with event: NSEvent) { receive?(event) }

  override func draw(_ dirtyRect: NSRect) {
    NSColor.controlBackgroundColor.setFill()
    bounds.fill()
    for (index, target) in targets.enumerated() {
      let p = convert(target, from: nil)
      let color = index == 0 ? NSColor.systemBlue : NSColor.systemGreen
      color.setStroke()
      color.setFill()
      let circle = NSBezierPath(ovalIn: NSRect(x: p.x - 14, y: p.y - 14, width: 28, height: 28))
      circle.lineWidth = 2
      circle.stroke()
      NSBezierPath(ovalIn: NSRect(x: p.x - 3, y: p.y - 3, width: 6, height: 6)).fill()
    }
  }
}

@MainActor
private final class BackgroundProbe: NSObject, NSTextViewDelegate {
  let window = NSWindow(
    contentRect: NSRect(x: 0, y: 0, width: 760, height: 480),
    styleMask: [.titled], backing: .buffered, defer: false)
  let question = NSTextField(wrappingLabelWithString: "")
  let receipt = NSTextField(labelWithString: "")
  let canvas = Canvas(frame: NSRect(x: 22, y: 110, width: 716, height: 196))
  let editor = NSTextView(frame: NSRect(x: 22, y: 44, width: 485, height: 42))

  private let output: URL
  private let input: URL
  private var task: Question?
  private var lastTask: Data?
  private var lastReport: Report?
  private var lastText = ""
  private var initialPointer = NSPoint.zero
  private var initialPID: pid_t = 0
  private var interference = false
  private var actions = 0
  private var rejected = false
  private var completed = false
  private var down = false
  private var dragged = false
  private var secondClick = false
  private var monitor: Any?
  private var eventTrace: [String] = []

  init(output: URL) {
    self.output = output
    input = output.appendingPathExtension("task")
    super.init()
    window.title = "CUA Background"
    window.isReleasedWhenClosed = false
    question.frame = NSRect(x: 22, y: 320, width: 716, height: 140)
    question.font = .systemFont(ofSize: 15)
    question.maximumNumberOfLines = 0
    question.lineBreakMode = .byCharWrapping
    question.setAccessibilityLabel("Task")
    receipt.frame = NSRect(x: 526, y: 48, width: 212, height: 34)
    receipt.font = .monospacedSystemFont(ofSize: 20, weight: .semibold)
    receipt.setAccessibilityLabel("Result")
    editor.setAccessibilityLabel("Input")
    editor.isEditable = true
    editor.isRichText = false
    editor.isAutomaticTextReplacementEnabled = false
    editor.isAutomaticSpellingCorrectionEnabled = false
    editor.isContinuousSpellCheckingEnabled = false
    editor.isAutomaticDashSubstitutionEnabled = false
    editor.textContainerInset = NSSize(width: 8, height: 8)
    editor.font = .systemFont(ofSize: 18)
    editor.delegate = self
    for view in [question, canvas, editor, receipt] as [NSView] {
      window.contentView?.addSubview(view)
    }
    canvas.receive = { [weak self] event in self?.pointer(event) }
    window.initialFirstResponder = editor
    window.center()
    window.orderFrontRegardless()
    _ = window.makeFirstResponder(editor)

    let tracked: NSEvent.EventTypeMask = [
      .leftMouseDown, .rightMouseDown, .otherMouseDown, .leftMouseUp, .rightMouseUp, .otherMouseUp,
      .scrollWheel, .keyDown, .keyUp,
    ]
    monitor = NSEvent.addLocalMonitorForEvents(matching: tracked) { [weak self] event in
      guard let self, let task = self.task else { return event }
      self.trace("app", event)
      if event.type == .keyDown || event.type == .keyUp {
        // Printable input must reach the real editor before it counts.
        if task.kind == .text && ![96, 97, 98, 100].contains(event.keyCode) { return event }
        self.keyboard(event, task)
        return nil
      }
      // A click outside the canvas must count as a mistake. Success requires
      // the event to reach the canvas through normal AppKit dispatch.
      if event.window !== self.window || !self.canvas.frame.contains(event.locationInWindow) {
        self.actions += 1
        self.reject()
        return nil
      }
      return event
    }
  }

  // Distinguish application delivery from native NSView hit testing. Keep
  // only local event types and points, never characters or unrelated windows.
  private func trace(_ recipient: String, _ event: NSEvent) {
    if eventTrace.count >= 24 { return }
    var entry = "\(recipient) \(event.type.rawValue)"
    if event.window === window {
      if event.type != .keyDown && event.type != .keyUp {
        entry += " \(event.locationInWindow.x),\(event.locationInWindow.y)"
      }
    } else {
      entry += " no target window"
    }
    eventTrace.append(entry)
  }

  private func loadTask() {
    guard let data = try? Data(contentsOf: input), data != lastTask,
      let next = try? JSONDecoder().decode(Question.self, from: data),
      (1...10).contains(next.round), next.round > (task?.round ?? 0), !next.prompt.isEmpty
    else { return }
    lastTask = data
    task = nil
    eventTrace.removeAll()
    actions = 0
    rejected = false
    completed = false
    secondClick = false
    down = false
    dragged = false
    lastText = ""
    editor.string = ""
    editor.setSelectedRange(NSRange(location: 0, length: 0))
    _ = window.makeFirstResponder(editor)
    receipt.stringValue = ""
    question.stringValue = next.prompt
    var targets = [NSPoint]()
    if next.kind.button != nil || next.kind == .scroll, let first = next.location(window.frame) {
      targets.append(first)
    }
    if next.kind == .drag, let last = next.location(window.frame, end: true) {
      targets.append(last)
    }
    canvas.targets = targets
    window.displayIfNeeded()
    initialPointer = NSEvent.mouseLocation
    initialPID = foreground
    interference = initialPID == getpid() || initialPID == 0
    task = next
  }

  private var foreground: pid_t {
    NSWorkspace.shared.frontmostApplication?.processIdentifier ?? 0
  }

  private func reject() {
    rejected = true
    receipt.stringValue = ""
  }

  private func finish() {
    guard !rejected, !completed, actions == 1 else { reject(); return }
    completed = true
  }

  private func atTarget(_ event: NSEvent, _ task: Question, end: Bool = false) -> Bool {
    guard event.window === window, let target = task.location(window.frame, end: end) else {
      return false
    }
    // Allow only native point/pixel rounding, not a title-bar offset.
    return abs(event.locationInWindow.x - target.x) <= 2
      && abs(event.locationInWindow.y - target.y) <= 2
  }

  private func pointer(_ event: NSEvent) {
    guard let task else { return }
    trace("canvas", event)
    if !event.modifierFlags.intersection([.shift, .control, .option, .command]).isEmpty {
      reject()
    }
    switch event.type {
    case .scrollWheel:
      actions += 1
      guard task.kind == .scroll, atTarget(event, task), let cg = event.cgEvent,
        cg.getIntegerValueField(.scrollWheelEventDeltaAxis1) == -1,
        cg.getIntegerValueField(.scrollWheelEventDeltaAxis2) == 0
      else { reject(); return }
      finish()
    case .leftMouseDown, .rightMouseDown, .otherMouseDown:
      if completed || !secondClick || event.clickCount != 2 { actions += 1 }
      guard !completed, !down, event.buttonNumber == task.kind.button,
        event.clickCount == (secondClick ? 2 : 1), atTarget(event, task)
      else { reject(); return }
      down = true
    case .leftMouseDragged, .rightMouseDragged, .otherMouseDragged:
      guard down, task.kind == .drag, event.type == .leftMouseDragged else {
        reject()
        return
      }
      if !atTarget(event, task) { dragged = true }
    case .leftMouseUp, .rightMouseUp, .otherMouseUp:
      guard down, event.buttonNumber == task.kind.button, dragged == (task.kind == .drag),
        event.clickCount == (secondClick ? 2 : 1), atTarget(event, task, end: dragged)
      else { reject(); return }
      down = false
      if task.kind == .double && !secondClick { secondClick = true }
      else { finish() }
    default: break
    }
  }

  private func keyboard(_ event: NSEvent, _ task: Question) {
    if event.type == .keyDown { actions += 1 }
    let keys: [String: UInt16] = ["F5": 96, "F6": 97, "F7": 98, "F8": 100]
    let flags = event.modifierFlags.intersection([.shift, .option, .command, .control])
    let expected: NSEvent.ModifierFlags = task.kind == .shortcut ? [.shift] : []
    guard task.kind == .key || task.kind == .shortcut, flags == expected,
      window.firstResponder === editor, event.window == nil || event.window === window,
      event.keyCode == keys[task.key ?? ""], event.type != .keyDown || !event.isARepeat,
      down == (event.type == .keyUp)
    else { reject(); return }
    down = event.type == .keyDown
    if !down { finish() }
  }

  func textDidChange(_ notification: Notification) { checkEditor() }

  private func checkEditor() {
    guard let task, editor.string != lastText else { return }
    let prior = lastText
    lastText = editor.string
    guard task.kind == .text, let expected = task.code, !expected.isEmpty,
      !completed, lastText.hasPrefix(prior), expected.hasPrefix(lastText)
    else {
      if let expected = task.code, !expected.isEmpty, lastText.hasPrefix(expected + expected) {
        // A pair of AX insertions can land between adjacent timer ticks.
        actions = max(actions + 1, lastText.components(separatedBy: expected).count - 1)
      } else { actions += 1 }
      reject()
      return
    }
    if lastText == expected {
      actions += 1
      finish()
    }
  }

  @objc func tick(_ timer: Timer) { sample() }

  func sample() {
    loadTask()
    // AX edits do not always run NSTextViewDelegate callbacks.
    checkEditor()
    let point = NSEvent.mouseLocation
    let pid = foreground
    if task != nil && (point != initialPointer || pid != initialPID) { interference = true }
    let success = completed && !rejected && !interference && actions == 1
    if success && receipt.stringValue.isEmpty {
      receipt.stringValue = "OK-" + UUID().uuidString.prefix(8).lowercased()
      window.displayIfNeeded()
    } else if !success && !receipt.stringValue.isEmpty {
      receipt.stringValue = ""
    }
    let report = Report(
      pid: getpid(), round: task?.round ?? 0, success: success,
      receipt: receipt.stringValue, actions: actions, interference: interference,
      foreground: pid, pointerX: point.x, pointerY: point.y, eventTrace: eventTrace)
    guard lastReport != report else { return }
    do {
      try JSONEncoder().encode(report).write(to: output, options: .atomic)
      lastReport = report
    } catch { exit(1) }
  }
}

MainActor.assumeIsolated {
  let app = NSApplication.shared
  app.setActivationPolicy(.regular)
  let probe = BackgroundProbe(output: URL(fileURLWithPath: CommandLine.arguments[1]))
  probe.sample()
  let timer = Timer(timeInterval: 0.025, target: probe, selector: #selector(BackgroundProbe.tick(_:)),
    userInfo: nil, repeats: true)
  RunLoop.main.add(timer, forMode: .common)
  app.run()
}
