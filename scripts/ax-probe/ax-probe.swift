// ax-probe: what the focused text field of the frontmost app exposes to
// Accessibility, as Handy's in-place capture sees it.
//
// It prints shapes only: bundle id, roles, attribute names, lengths, offsets,
// error codes, and notification counts. It never prints field text.
//
// Usage (the terminal that runs it needs Accessibility permission):
//   swift ax-probe.swift [--delay 5] [--watch 15] [--marker WORD] [--manual-ax]
//
//   --delay N     seconds to switch to the target app and click in the field
//   --watch N     then count AXValueChanged notifications while you edit
//   --marker W    a word you typed in the field; prints where it stands
//                 relative to the caret (offsets only)
//   --manual-ax   if no focused element: set AXManualAccessibility (Electron)
//                 for the test, retry, then set it back to false

import AppKit
import ApplicationServices

var delay = 5.0
var watch = 0.0
var marker: String? = nil
var manualAX = false
var args = Array(CommandLine.arguments.dropFirst())
while !args.isEmpty {
    let a = args.removeFirst()
    switch a {
    case "--delay": delay = Double(args.removeFirst()) ?? delay
    case "--watch": watch = Double(args.removeFirst()) ?? watch
    case "--marker": marker = args.removeFirst()
    case "--manual-ax": manualAX = true
    default: print("unknown argument \(a)"); exit(2)
    }
}

func p(_ s: String) { print(s); fflush(stdout) }

guard AXIsProcessTrusted() else {
    p("This terminal is not trusted for Accessibility. Add it in System Settings > Privacy & Security > Accessibility, then run again.")
    exit(1)
}

func attr(_ e: AXUIElement, _ name: String) -> (AXError, CFTypeRef?) {
    var v: CFTypeRef?
    let err = AXUIElementCopyAttributeValue(e, name as CFString, &v)
    return (err, v)
}
func str(_ e: AXUIElement, _ name: String) -> String? {
    let (err, v) = attr(e, name)
    return err == .success ? v as? String : nil
}
func range(_ e: AXUIElement) -> (AXError, CFRange?) {
    let (err, v) = attr(e, "AXSelectedTextRange")
    guard err == .success, let v = v, CFGetTypeID(v) == AXValueGetTypeID() else { return (err, nil) }
    var r = CFRange(location: 0, length: 0)
    return AXValueGetValue(v as! AXValue, .cfRange, &r) ? (err, r) : (err, nil)
}
func names(_ e: AXUIElement) -> [String] {
    var n: CFArray?
    return AXUIElementCopyAttributeNames(e, &n) == .success ? (n as? [String] ?? []) : []
}
func paramNames(_ e: AXUIElement) -> [String] {
    var n: CFArray?
    return AXUIElementCopyParameterizedAttributeNames(e, &n) == .success ? (n as? [String] ?? []) : []
}

p("Switch to the target app and click in its text field. Reading in \(Int(delay)) s...")
Thread.sleep(forTimeInterval: delay)

guard let front = NSWorkspace.shared.frontmostApplication else { p("no frontmost app"); exit(1) }
let pid = front.processIdentifier
let bundle = front.bundleIdentifier ?? "?"
let electron = front.bundleURL.map {
    FileManager.default.fileExists(atPath: $0.appendingPathComponent("Contents/Frameworks/Electron Framework.framework").path)
} ?? false
p("app: \(bundle)  pid \(pid)  electron: \(electron)")

let appEl = AXUIElementCreateApplication(pid)
AXUIElementSetMessagingTimeout(appEl, 0.1)
for flag in ["AXManualAccessibility", "AXEnhancedUserInterface"] {
    let (err, v) = attr(appEl, flag)
    p("app \(flag): err \(err.rawValue) value \(String(describing: v as? Bool))")
}

func focused() -> (AXUIElement?, String) {
    var t0 = Date()
    let (errApp, v) = attr(appEl, "AXFocusedUIElement")
    let msApp = Int(Date().timeIntervalSince(t0) * 1000)
    if errApp == .success, let v = v { return ((v as! AXUIElement), "app element, \(msApp) ms") }
    t0 = Date()
    let sys = AXUIElementCreateSystemWide()
    AXUIElementSetMessagingTimeout(sys, 0.1)
    let (errSys, vs) = attr(sys, "AXFocusedUIElement")
    let msSys = Int(Date().timeIntervalSince(t0) * 1000)
    if errSys == .success, let vs = vs { return ((vs as! AXUIElement), "system-wide (app said \(errApp.rawValue) in \(msApp) ms)") }
    return (nil, "app error \(errApp.rawValue) in \(msApp) ms; system-wide error \(errSys.rawValue) in \(msSys) ms")
}

var (el, how) = focused()
p("focused element: \(el == nil ? "NONE" : "found") via \(how)")
if el == nil {
    Thread.sleep(forTimeInterval: 0.015)
    (el, how) = focused()
    p("retry after 15 ms: \(el == nil ? "NONE" : "found") via \(how)")
}
var setManual = false
if el == nil && manualAX {
    let err = AXUIElementSetAttributeValue(appEl, "AXManualAccessibility" as CFString, kCFBooleanTrue)
    setManual = err == .success
    p("set AXManualAccessibility=true: err \(err.rawValue)")
    for wait in [0.1, 0.3, 1.0] {
        Thread.sleep(forTimeInterval: wait)
        (el, how) = focused()
        p("after \(wait) s more: \(el == nil ? "NONE" : "found") via \(how)")
        if el != nil { break }
    }
}
defer {
    if setManual {
        let err = AXUIElementSetAttributeValue(appEl, "AXManualAccessibility" as CFString, kCFBooleanFalse)
        p("set AXManualAccessibility back to false: err \(err.rawValue)")
    }
}

func describe(_ e: AXUIElement, _ label: String) {
    AXUIElementSetMessagingTimeout(e, 0.1)
    p("\(label): role \(str(e, "AXRole") ?? "-")  subrole \(str(e, "AXSubrole") ?? "-")")
    p("  attributes: \(names(e).sorted().joined(separator: ", "))")
    p("  parameterized: \(paramNames(e).sorted().joined(separator: ", "))")
    let (rerr, r) = range(e)
    p("  AXSelectedTextRange: err \(rerr.rawValue) \(r.map { "location \($0.location) length \($0.length)" } ?? "-")")
    let (nerr, n) = attr(e, "AXNumberOfCharacters")
    p("  AXNumberOfCharacters: err \(nerr.rawValue) \((n as? Int).map(String.init) ?? "-")")
    let (verr, v) = attr(e, "AXValue")
    let value = v as? String
    p("  AXValue: err \(verr.rawValue) \(value.map { "string, \($0.utf16.count) UTF-16 units, \($0.filter { $0 == "\n" }.count) line breaks" } ?? String(describing: v.map { CFGetTypeID($0) }))")
    var settable = DarwinBoolean(false)
    AXUIElementIsAttributeSettable(e, "AXValue" as CFString, &settable)
    p("  AXValue settable: \(settable.boolValue)")
    if let r = r {
        var q = CFRange(location: max(0, r.location - 8), length: 32)
        if let param = AXValueCreate(.cfRange, &q) {
            var out: CFTypeRef?
            let err = AXUIElementCopyParameterizedAttributeValue(e, "AXStringForRange" as CFString, param, &out)
            p("  AXStringForRange(caret-8, 32): err \(err.rawValue) \((out as? String).map { "\($0.utf16.count) units" } ?? "-")")
        }
    }
    if let value = value {
        // Terminal rows padded with spaces before a line break?
        let padded = value.components(separatedBy: "\n").filter { $0.hasSuffix("  ") }.count
        p("  lines ending in 2+ spaces: \(padded)")
        if let m = marker, let r = r {
            let units = Array(value.utf16)
            let mu = Array(m.utf16)
            var hits: [Int] = []
            if mu.count <= units.count {
                for i in 0...(units.count - mu.count) where Array(units[i..<(i + mu.count)]) == mu { hits.append(i) }
            }
            p("  marker: \(hits.count) hit(s); offsets relative to caret: \(hits.map { $0 - r.location })")
        }
    }
}

guard let focusedEl = el else {
    p("No focused element: capture counts this paste as skip_no_element.")
    exit(0)
}
describe(focusedEl, "focused")

// A web area or group with no text range: look for the focused text field
// inside it, a few levels deep.
if range(focusedEl).1 == nil {
    func search(_ e: AXUIElement, _ depth: Int, _ path: [String]) -> Bool {
        if depth > 8 { return false }
        let (_, kids) = attr(e, "AXChildren")
        for k in (kids as? [AXUIElement]) ?? [] {
            let role = str(k, "AXRole") ?? "-"
            let (_, f) = attr(k, "AXFocused")
            if (f as? Bool) == true, range(k).1 != nil {
                p("focused text descendant at depth \(depth + 1): \((path + [role]).joined(separator: " > "))")
                describe(k, "descendant")
                return true
            }
            if search(k, depth + 1, path + [role]) { return true }
        }
        return false
    }
    if !search(focusedEl, 0, [str(focusedEl, "AXRole") ?? "-"]) { p("no focused text descendant found") }
}

if watch > 0 {
    var count = 0
    var observer: AXObserver?
    let cb: AXObserverCallback = { _, _, _, refcon in
        refcon!.assumingMemoryBound(to: Int.self).pointee += 1
    }
    let ptr = UnsafeMutablePointer<Int>.allocate(capacity: 1)
    ptr.pointee = 0
    var err = AXObserverCreate(pid, cb, &observer)
    if err == .success, let o = observer {
        err = AXObserverAddNotification(o, focusedEl, kAXValueChangedNotification as CFString, ptr)
        p("AXValueChanged registration: err \(err.rawValue)")
        CFRunLoopAddSource(CFRunLoopGetCurrent(), AXObserverGetRunLoopSource(o), .defaultMode)
    } else {
        p("observer creation: err \(err.rawValue)")
    }
    p("Edit the field now for \(Int(watch)) s (type, fix a word, maybe send)...")
    var lastLen = (attr(focusedEl, "AXNumberOfCharacters").1 as? Int) ?? -1
    var lengthChanges = 0
    let end = Date().addingTimeInterval(watch)
    while Date() < end {
        CFRunLoopRunInMode(.defaultMode, 0.1, false)
        let len = (attr(focusedEl, "AXNumberOfCharacters").1 as? Int) ?? -1
        if len != lastLen { lengthChanges += 1; lastLen = len }
    }
    count = ptr.pointee
    p("AXValueChanged notifications: \(count); length changes seen by 100 ms polling: \(lengthChanges)")
    if count == 0 && lengthChanges > 0 { p("=> the app sends no value notifications: capture uses its polling fallback") }
}
