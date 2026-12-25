import AppKit
import CoreGraphics
import Foundation

final class EventLogger {
    private let handle: FileHandle
    private let lock = NSLock()
    let pid: Int32 = ProcessInfo.processInfo.processIdentifier

    init(path: String) throws {
        FileManager.default.createFile(atPath: path, contents: nil)
        guard let fh = FileHandle(forWritingAtPath: path) else {
            throw NSError(domain: "SyntheticWindow", code: 1, userInfo: [NSLocalizedDescriptionKey: "Cannot open log \(path)"])
        }
        self.handle = fh
    }

    func log(_ kind: String, windowId: Int, extra: [String: Any] = [:]) {
        lock.lock()
        defer { lock.unlock() }
        var payload: [String: Any] = [
            "ts_ms": Date().timeIntervalSince1970 * 1000.0,
            "pid": pid,
            "window_id": windowId,
            "kind": kind,
        ]
        for (k, v) in extra {
            payload[k] = v
        }
        if let data = try? JSONSerialization.data(withJSONObject: payload),
           var line = String(data: data, encoding: .utf8)?.data(using: .utf8) {
            line.append(0x0A)
            try? handle.write(contentsOf: line)
        }
    }
}

final class DragPadView: NSView {
    var logger: EventLogger?
    var labelText: String = "DragPad"
    private var tracking: NSTrackingArea?
    var clickCountLogged = 0
    var dragEventsLogged = 0
    var moveEventsLogged = 0

    override var acceptsFirstResponder: Bool { true }
    override func acceptsFirstMouse(for event: NSEvent?) -> Bool { true }

    override func updateTrackingAreas() {
        super.updateTrackingAreas()
        if let tracking { removeTrackingArea(tracking) }
        let area = NSTrackingArea(
            rect: bounds,
            options: [.mouseMoved, .mouseEnteredAndExited, .activeAlways, .inVisibleRect],
            owner: self,
            userInfo: nil
        )
        addTrackingArea(area)
        tracking = area
    }

    override func draw(_ dirtyRect: NSRect) {
        NSColor(calibratedRed: 0.16, green: 0.22, blue: 0.32, alpha: 1.0).setFill()
        dirtyRect.fill()
        let attrs: [NSAttributedString.Key: Any] = [
            .foregroundColor: NSColor.white,
            .font: NSFont.monospacedSystemFont(ofSize: 13, weight: .medium),
        ]
        NSString(string: labelText).draw(at: NSPoint(x: 12, y: bounds.height - 28), withAttributes: attrs)
    }

    private func wid() -> Int { window?.windowNumber ?? -1 }

    override func mouseDown(with event: NSEvent) {
        clickCountLogged += 1
        let pt = convert(event.locationInWindow, from: nil)
        logger?.log("mouseDown", windowId: wid(), extra: ["x": pt.x, "y": pt.y, "count": clickCountLogged])
        window?.makeFirstResponder(self)
    }

    override func mouseDragged(with event: NSEvent) {
        dragEventsLogged += 1
        let pt = convert(event.locationInWindow, from: nil)
        logger?.log("mouseDragged", windowId: wid(), extra: ["x": pt.x, "y": pt.y, "count": dragEventsLogged])
    }

    override func mouseUp(with event: NSEvent) {
        let pt = convert(event.locationInWindow, from: nil)
        logger?.log("mouseUp", windowId: wid(), extra: ["x": pt.x, "y": pt.y])
    }

    override func mouseMoved(with event: NSEvent) {
        moveEventsLogged += 1
        let pt = convert(event.locationInWindow, from: nil)
        logger?.log("mouseMoved", windowId: wid(), extra: ["x": pt.x, "y": pt.y, "count": moveEventsLogged])
    }

    override func scrollWheel(with event: NSEvent) {
        logger?.log("scrollWheel", windowId: wid(), extra: ["dx": event.scrollingDeltaX, "dy": event.scrollingDeltaY])
    }

    override func isAccessibilityElement() -> Bool { true }
    override func accessibilityRole() -> NSAccessibility.Role? { .group }
    override func accessibilityLabel() -> String? { labelText }
    override func accessibilityIdentifier() -> String { "DragPad" }
}

final class InstrumentedTextField: NSTextField, NSTextFieldDelegate {
    var logger: EventLogger?

    func controlTextDidChange(_ obj: Notification) {
        logger?.log("textChanged", windowId: window?.windowNumber ?? -1, extra: ["value": stringValue])
    }

    override var stringValue: String {
        didSet {
            logger?.log("stringValueSet", windowId: window?.windowNumber ?? -1, extra: ["value": stringValue])
        }
    }
}

final class AppDelegate: NSObject, NSApplicationDelegate {
    let titleText: String
    let secondTitleText: String?
    let logPath: String
    let xPos: CGFloat
    let yPos: CGFloat
    let ttlSec: Double
    var window: NSWindow!
    var window2: NSWindow?
    var logger: EventLogger!
    var textField: InstrumentedTextField!
    var textField2: InstrumentedTextField?
    var buttonHits = [String: Int]()
    var buttonHits2 = [String: Int]()

    init(titleText: String, secondTitleText: String?, logPath: String, xPos: CGFloat, yPos: CGFloat, ttlSec: Double) {
        self.titleText = titleText
        self.secondTitleText = secondTitleText
        self.logPath = logPath
        self.xPos = xPos
        self.yPos = yPos
        self.ttlSec = ttlSec
    }

    @objc func onTargetButton(_ sender: NSButton) {
        let id = sender.identifier?.rawValue ?? sender.title
        let wid = sender.window?.windowNumber ?? window.windowNumber
        if let w2 = window2, wid == w2.windowNumber {
            buttonHits2[id, default: 0] += 1
            logger.log("buttonClick", windowId: wid, extra: [
                "button": id,
                "hits": buttonHits2[id] ?? 1,
            ])
        } else {
            buttonHits[id, default: 0] += 1
            logger.log("buttonClick", windowId: wid, extra: [
                "button": id,
                "hits": buttonHits[id] ?? 1,
            ])
        }
    }

    private func buildWindow(title: String, x: CGFloat, y: CGFloat) -> (NSWindow, InstrumentedTextField) {
        let rect = NSRect(x: x, y: y, width: 420, height: 300)
        let win = NSWindow(
            contentRect: rect,
            styleMask: [.titled, .closable],
            backing: .buffered,
            defer: false
        )
        win.title = title
        win.animationBehavior = .none
        win.isReleasedWhenClosed = false

        let content = NSView(frame: NSRect(x: 0, y: 0, width: 420, height: 300))
        win.contentView = content

        let pad = DragPadView(frame: NSRect(x: 20, y: 120, width: 380, height: 150))
        pad.logger = logger
        pad.labelText = "\(title) DragPad"
        content.addSubview(pad)

        let btnNames = ["BtnOne", "BtnTwo", "BtnThree"]
        for (idx, name) in btnNames.enumerated() {
            let btn = NSButton(title: name, target: self, action: #selector(onTargetButton(_:)))
            btn.frame = NSRect(x: 20 + idx * 130, y: 70, width: 115, height: 34)
            btn.identifier = NSUserInterfaceItemIdentifier(name)
            btn.setAccessibilityLabel(name)
            btn.setAccessibilityIdentifier(name)
            content.addSubview(btn)
        }

        let field = InstrumentedTextField(frame: NSRect(x: 20, y: 20, width: 380, height: 32))
        field.placeholderString = "MarkerInput"
        field.delegate = field
        field.logger = logger
        field.setAccessibilityLabel("MarkerInput")
        field.setAccessibilityIdentifier("MarkerInput")
        content.addSubview(field)

        // Order to the BACK without ever activating the app or stealing key/frontmost focus!
        win.orderBack(nil)
        win.displayIfNeeded()
        let selfPid = Int(ProcessInfo.processInfo.processIdentifier)
        var registered = false
        for _ in 0..<250 {
            if let list = CGWindowListCopyWindowInfo([.optionAll], kCGNullWindowID) as? [[String: Any]],
               list.contains(where: { entry in
                   guard (entry[kCGWindowNumber as String] as? Int) == win.windowNumber,
                         (entry[kCGWindowOwnerPID as String] as? Int) == selfPid,
                         let owner = entry[kCGWindowOwnerName as String] as? String, !owner.isEmpty,
                         (entry[kCGWindowLayer as String] as? Int) == 0,
                         let alpha = (entry[kCGWindowAlpha as String] as? NSNumber)?.doubleValue, alpha > 0,
                         let boundsDict = entry[kCGWindowBounds as String] as? NSDictionary,
                         let rect = CGRect(dictionaryRepresentation: boundsDict),
                         rect.width >= 40, rect.height >= 40
                   else { return false }
                   return true
               }) {
                registered = true
                break
            }
            // Pump the main RunLoop so AppKit flushes the off-focus window transaction to WindowServer.
            RunLoop.current.run(until: Date(timeIntervalSinceNow: 0.02))
        }
        if !registered {
            fputs("Synthetic window \(win.windowNumber) did not appear in CGWindowList within 5s\n", stderr)
            exit(1)
        }
        return (win, field)
    }

    func shutdownPayload() -> [String: Any] {
        var extra: [String: Any] = [
            "final_text": textField?.stringValue ?? "",
            "button_hits": buttonHits,
        ]
        if let w2 = window2 {
            extra["second_window_id"] = w2.windowNumber
            extra["second_final_text"] = textField2?.stringValue ?? ""
            extra["second_button_hits"] = buttonHits2
        }
        return extra
    }

    func applicationDidFinishLaunching(_ notification: Notification) {
        do {
            logger = try EventLogger(path: logPath)
        } catch {
            fputs("Logger error: \(error)\n", stderr)
            exit(1)
        }

        let (win1, field1) = buildWindow(title: titleText, x: xPos, y: yPos)
        window = win1
        textField = field1
        logger.log("ready", windowId: window.windowNumber, extra: ["title": titleText])

        var ready: [String: Any] = [
            "ts_ms": Date().timeIntervalSince1970 * 1000.0,
            "pid": ProcessInfo.processInfo.processIdentifier,
            "window_id": window.windowNumber,
            "title": titleText,
            "frame": [
                "x": window.frame.origin.x,
                "y": window.frame.origin.y,
                "w": window.frame.size.width,
                "h": window.frame.size.height,
            ],
            "kind": "ready",
        ]
        if let second = secondTitleText {
            let (win2, field2) = buildWindow(title: second, x: xPos, y: yPos + 340)
            window2 = win2
            textField2 = field2
            logger.log("ready", windowId: win2.windowNumber, extra: ["title": second])
            ready["second_window_id"] = win2.windowNumber
            ready["second_title"] = second
        }
        if let data = try? JSONSerialization.data(withJSONObject: ready),
           let s = String(data: data, encoding: .utf8) {
            print(s)
            fflush(stdout)
        }

        DispatchQueue.main.asyncAfter(deadline: .now() + ttlSec) { [weak self] in
            guard let self else { exit(0) }
            self.logger.log("shutdown", windowId: self.window.windowNumber, extra: self.shutdownPayload())
            NSApp.terminate(nil)
        }
    }
}

var titleArg = "CortanaSynthWindow"
var secondTitleArg: String? = nil
var logArg = ""
var xArg: CGFloat = 80
var yArg: CGFloat = 80
var ttlArg: Double = 25.0

var i = 1
let args = CommandLine.arguments
while i < args.count {
    switch args[i] {
    case "--title": i += 1; if i < args.count { titleArg = args[i] }
    case "--second-title": i += 1; if i < args.count { secondTitleArg = args[i] }
    case "--log": i += 1; if i < args.count { logArg = args[i] }
    case "--x": i += 1; if i < args.count { xArg = CGFloat(Double(args[i]) ?? 80) }
    case "--y": i += 1; if i < args.count { yArg = CGFloat(Double(args[i]) ?? 80) }
    case "--ttl": i += 1; if i < args.count { ttlArg = Double(args[i]) ?? 25.0 }
    default: break
    }
    i += 1
}

guard !logArg.isEmpty else { exit(2) }
let app = NSApplication.shared
app.setActivationPolicy(.accessory)
let delegate = AppDelegate(titleText: titleArg, secondTitleText: secondTitleArg, logPath: logArg, xPos: xArg, yPos: yArg, ttlSec: ttlArg)
app.delegate = delegate
signal(SIGTERM, SIG_IGN)
let sigSrc = DispatchSource.makeSignalSource(signal: SIGTERM, queue: .main)
sigSrc.setEventHandler {
    delegate.logger?.log("shutdown", windowId: delegate.window?.windowNumber ?? -1, extra: delegate.shutdownPayload())
    exit(0)
}
sigSrc.resume()
app.run()
