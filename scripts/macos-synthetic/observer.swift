import AppKit
import CoreGraphics
import Foundation

// Samples frontmost app, global cursor position, and general pasteboard changeCount without touching anything.
var durationSec = 10.0
var outPath = ""
var idx = 1
let args = CommandLine.arguments
while idx < args.count {
    switch args[idx] {
    case "--duration": idx += 1; if idx < args.count { durationSec = Double(args[idx]) ?? 10.0 }
    case "--out": idx += 1; if idx < args.count { outPath = args[idx] }
    default: break
    }
    idx += 1
}

guard !outPath.isEmpty else { exit(2) }
FileManager.default.createFile(atPath: outPath, contents: nil)
guard let fh = FileHandle(forWritingAtPath: outPath) else { exit(1) }

func sample(_ tag: String) {
    let front = NSWorkspace.shared.frontmostApplication
    let event = CGEvent(source: nil)
    let loc = event?.location ?? .zero
    let pb = NSPasteboard.general.changeCount
    let row: [String: Any] = [
        "ts_ms": Date().timeIntervalSince1970 * 1000.0,
        "tag": tag,
        "valid": front != nil && event != nil,
        "frontmost_pid": front?.processIdentifier ?? -1,
        "cursor_x": loc.x,
        "cursor_y": loc.y,
        "pasteboard_change_count": pb,
    ]
    if let data = try? JSONSerialization.data(withJSONObject: row),
       var line = String(data: data, encoding: .utf8)?.data(using: .utf8) {
        line.append(0x0A)
        try? fh.write(contentsOf: line)
    }
}

signal(SIGTERM, SIG_IGN)
let sig = DispatchSource.makeSignalSource(signal: SIGTERM, queue: .main)
sig.setEventHandler {
    sample("end")
    exit(0)
}
sig.resume()

sample("start")
print("READY")
fflush(stdout)

let timer = DispatchSource.makeTimerSource(queue: .main)
timer.schedule(deadline: .now() + .milliseconds(25), repeating: .milliseconds(25))
let deadline = Date().addingTimeInterval(durationSec)
timer.setEventHandler {
    sample("tick")
    if Date() >= deadline {
        sample("end")
        exit(0)
    }
}
timer.resume()
RunLoop.main.run()
