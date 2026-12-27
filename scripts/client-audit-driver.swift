// Optional release helper for a verified process in the running audit.
import ApplicationServices
import Carbon.HIToolbox
import Darwin
import Foundation
import Security

struct Refusal: Error, CustomStringConvertible {
    let description: String
    init(_ message: String) { description = message }
}

func requireGrant(_ trusted: Bool) throws {
    guard trusted else {
        throw Refusal("Accessibility permission is required for the gate terminal.")
    }
}

func processInfo(_ pid: pid_t) throws -> proc_bsdinfo {
    var info = proc_bsdinfo()
    let size = Int32(MemoryLayout<proc_bsdinfo>.size)
    guard pid > 1,
          proc_pidinfo(pid, PROC_PIDTBSDINFO, 0, &info, size) == size,
          info.pbi_uid == getuid(), info.pbi_status != SZOMB else {
        throw Refusal("PID \(pid) is not a live process owned by this user.")
    }
    return info
}

struct Membership: Decodable {
    struct Member: Decodable {
        let pid: pid_t
        let seconds: UInt64
        let microseconds: UInt64
    }
    let app: String
    let cdhash: String
    let members: [Member]

    static func read(from directory: String) throws -> Membership {
        var info = stat()
        guard lstat(directory, &info) == 0, info.st_mode & S_IFMT == S_IFDIR,
              info.st_uid == getuid(), info.st_mode & 0o777 == 0o700 else {
            throw Refusal("The release capture directory must be private and owned by this user.")
        }
        let membership = directory + "/members.json"
        guard lstat(membership, &info) == 0, info.st_mode & S_IFMT == S_IFREG,
              info.st_uid == getuid(), info.st_mode & 0o077 == 0,
              info.st_size <= 65_536 else {
            throw Refusal("The release capture has no private membership record.")
        }
        return try JSONDecoder().decode(
            Self.self, from: Data(contentsOf: URL(fileURLWithPath: membership))
        )
    }
}

func liveHash(_ pid: pid_t, path: String) throws -> String {
    var buffer = [CChar](repeating: 0, count: Int(MAXPATHLEN * 4))
    guard proc_pidpath(pid, &buffer, UInt32(buffer.count)) > 0,
          buffer.withUnsafeBufferPointer({ String(validatingUTF8: $0.baseAddress!) }) == path else {
        throw Refusal("PID \(pid) does not have the installed executable path.")
    }
    let query = [kSecGuestAttributePid as String: NSNumber(value: pid)] as CFDictionary
    var guest: SecCode?
    var executable: SecStaticCode?
    var information: CFDictionary?
    guard SecCodeCopyGuestWithAttributes(nil, query, SecCSFlags(), &guest) == errSecSuccess,
          let guest, SecCodeCheckValidity(guest, SecCSFlags(), nil) == errSecSuccess,
          SecCodeCopyStaticCode(guest, SecCSFlags(), &executable) == errSecSuccess,
          let executable,
          SecCodeCopySigningInformation(executable, SecCSFlags(rawValue: kSecCSSigningInformation),
                                        &information) == errSecSuccess,
          let entries = information as? [String: Any],
          let unique = entries[kSecCodeInfoUnique as String] as? Data else {
        throw Refusal("Could not verify the running code hash of PID \(pid).")
    }
    return unique.map { String(format: "%02x", $0) }.joined()
}

struct Child {
    let pid: pid_t
    let capture: String

    func verify() throws {
        let book = try Membership.read(from: capture)
        let process = try processInfo(pid)
        guard book.members.contains(where: {
            $0.pid == pid && $0.seconds == process.pbi_start_tvsec
                && $0.microseconds == process.pbi_start_tvusec
        }) else {
            throw Refusal("PID \(pid) is outside the release audit's live set.")
        }
        guard try liveHash(pid, path: book.app) == book.cdhash else {
            throw Refusal("PID \(pid) has a different running code hash.")
        }
        let current = try processInfo(pid)
        guard current.pbi_start_tvsec == process.pbi_start_tvsec,
              current.pbi_start_tvusec == process.pbi_start_tvusec else {
            throw Refusal("PID \(pid) changed during identity verification.")
        }
    }
}

func attribute<T>(_ node: AXUIElement, _ name: String, as type: T.Type = T.self) -> T? {
    var value: CFTypeRef?
    guard AXUIElementCopyAttributeValue(node, name as CFString, &value) == .success else {
        return nil
    }
    return value as? T
}

func strings(_ node: AXUIElement) -> [String] {
    [kAXTitleAttribute, kAXDescriptionAttribute, kAXValueAttribute,
     kAXPlaceholderValueAttribute, kAXIdentifierAttribute].compactMap {
        attribute(node, $0)
    }
}

struct Window {
    let number: CGWindowID
    let bounds: CGRect
}

func windows(_ pid: pid_t) -> [Window] {
    let info = CGWindowListCopyWindowInfo([.optionAll, .excludeDesktopElements],
                                         kCGNullWindowID) as? [[String: Any]] ?? []
    return info.compactMap { row in
        guard row[kCGWindowOwnerPID as String] as? Int32 == pid,
              row[kCGWindowLayer as String] as? Int == 0,
              let number = row[kCGWindowNumber as String] as? CGWindowID,
              let rawBounds = row[kCGWindowBounds as String] as? NSDictionary,
              let bounds = CGRect(dictionaryRepresentation: rawBounds),
              !bounds.isEmpty else { return nil }
        return Window(number: number, bounds: bounds)
    }
}

func point(_ node: AXUIElement) -> CGPoint? {
    var raw: CFTypeRef?
    var point = CGPoint.zero
    guard AXUIElementCopyAttributeValue(node, kAXPositionAttribute as CFString, &raw) == .success,
          let raw, CFGetTypeID(raw) == AXValueGetTypeID(),
          AXValueGetValue(raw as! AXValue, .cgPoint, &point) else { return nil }
    return point
}

func matchingWindow(_ node: AXUIElement, in owned: [Window]) -> Window? {
    guard let origin = point(node) else { return nil }
    let matches = owned.filter {
        abs($0.bounds.minX - origin.x) < 2 && abs($0.bounds.minY - origin.y) < 2
    }
    return matches.count == 1 ? matches[0] : nil
}

func find(_ role: String, _ label: String, in roots: [AXUIElement],
          pid: pid_t) throws -> AXUIElement? {
    var work = roots
    var visited = Set<AXUIElement>()
    var matches: [AXUIElement] = []
    while let node = work.popLast() {
        guard visited.insert(node).inserted else { continue }
        guard visited.count <= 10_000 else { throw Refusal("Accessibility tree exceeds 10,000 nodes.") }
        var owner = pid_t()
        guard AXUIElementGetPid(node, &owner) == .success, owner == pid else { continue }
        if attribute(node, kAXRoleAttribute, as: String.self) == role,
           strings(node).contains(where: { $0 == label }) {
            matches.append(node)
        }
        work.append(contentsOf: attribute(node, kAXChildrenAttribute, as: [AXUIElement].self) ?? [])
    }
    guard matches.count <= 1 else { throw Refusal("Multiple controls match \(role) \(label).") }
    return matches.first
}

func waitUntil<T>(_ seconds: Double, _ message: String, _ task: () throws -> T?) throws -> T {
    let until = ProcessInfo.processInfo.systemUptime + seconds
    repeat {
        if let result = try task() { return result }
        usleep(50_000)
    } while ProcessInfo.processInfo.systemUptime < until
    throw Refusal(message)
}

let keys: [String: CGKeyCode] = [
    "a": CGKeyCode(kVK_ANSI_A), "f": CGKeyCode(kVK_ANSI_F),
    "n": CGKeyCode(kVK_ANSI_N), "q": CGKeyCode(kVK_ANSI_Q),
    "t": CGKeyCode(kVK_ANSI_T), "w": CGKeyCode(kVK_ANSI_W),
    "space": CGKeyCode(kVK_Space), "escape": CGKeyCode(kVK_Escape),
    "return": CGKeyCode(kVK_Return), "tab": CGKeyCode(kVK_Tab),
    "backspace": CGKeyCode(kVK_Delete), "1": CGKeyCode(kVK_ANSI_1),
    "2": CGKeyCode(kVK_ANSI_2), "d": CGKeyCode(kVK_ANSI_D),
    "o": CGKeyCode(kVK_ANSI_O), "p": CGKeyCode(kVK_ANSI_P),
    ",": CGKeyCode(kVK_ANSI_Comma),
]
let modifiers: [String: CGEventFlags] = [
    "cmd": .maskCommand, "shift": .maskShift, "ctrl": .maskControl, "opt": .maskAlternate,
]

func key(_ code: CGKeyCode, flags: CGEventFlags, unicode: [UInt16] = [],
         child: Child, source: CGEventSource) throws {
    for down in [true, false] {
        try child.verify()
        guard let event = CGEvent(keyboardEventSource: source, virtualKey: code, keyDown: down) else {
            throw Refusal("Could not create a keyboard event.")
        }
        if !unicode.isEmpty {
            event.keyboardSetUnicodeString(stringLength: unicode.count, unicodeString: unicode)
        }
        event.flags = flags
        event.postToPid(child.pid)
    }
}

func run(_ args: [String]) throws {
    // The headless tests never query permission or call AX and event APIs.
    if args == ["--test-missing-grant"] { try requireGrant(false); return }
    if args == ["--test-child"] {
        _ = try FileHandle.standardInput.read(upToCount: 1)
        return
    }
    if args == ["--check-grant"] { try requireGrant(AXIsProcessTrusted()); return }
    guard args.count >= 3, let pid = pid_t(args[0]) else {
        throw Refusal("Usage: driver PID CAPTURE wait-window|wait|press|read|type|key|click-unlabeled [arguments]")
    }
    let child = Child(pid: pid, capture: args[1])
    try child.verify()
    let command = args[2]
    let operands = Array(args.dropFirst(3))
    if command == "check-member", operands.isEmpty { return }
    try requireGrant(AXIsProcessTrusted()) // No prompt, including on a missing grant.
    let app = AXUIElementCreateApplication(pid)
    AXUIElementSetMessagingTimeout(app, 0.5)

    func ownedWindows() throws -> [(AXUIElement, Window)] {
        try child.verify()
        let owned = windows(pid)
        let ax: [AXUIElement] = attribute(app, kAXWindowsAttribute) ?? []
        return ax.compactMap { node in matchingWindow(node, in: owned).map { (node, $0) } }
    }

    switch (command, operands.count) {
    case ("wait-window", 0), ("wait-window", 1):
        let match = try waitUntil(5, "Audited app window did not appear.") {
            try ownedWindows().first { node, _ in
                operands.isEmpty || strings(node).contains { $0.contains(operands[0]) }
            }
        }
        print(match.1.number)
    case ("wait", 2), ("press", 2), ("read", 3):
        let role = operands[0], label = operands[1]
        guard !label.isEmpty else { throw Refusal("Expected a control label.") }
        let node = try waitUntil(3, "Control did not appear: \(role) \(label).") {
            try find(role, label, in: ownedWindows().map { $0.0 }, pid: pid)
        }
        try child.verify()
        switch command {
        case "press":
            guard AXUIElementPerformAction(node, kAXPressAction as CFString) == .success else {
                throw Refusal("Control refused AXPress: \(role) \(label).")
            }
        case "read":
            let names = ["title": kAXTitleAttribute, "value": kAXValueAttribute]
            guard let name = names[operands[2]],
                  let value: Any = attribute(node, name) else {
                throw Refusal("Control has no AX \(operands[2]): \(role) \(label).")
            }
            print(value)
        default:
            break
        }
    case ("type", 1), ("key", 1), ("click-unlabeled", 3):
        guard let source = CGEventSource(stateID: .privateState),
              CGPreflightPostEventAccess(), !(try ownedWindows()).isEmpty else {
            throw Refusal("Could not post events to an owned audit window. Check Accessibility.")
        }
        if command == "type" {
            for character in operands[0] {
                try key(0, flags: [], unicode: Array(String(character).utf16),
                        child: child, source: source)
            }
        } else if command == "key" {
            var parts = operands[0].split(separator: "-", omittingEmptySubsequences: false).map(String.init)
            guard let name = parts.popLast(), let code = keys[name],
                  parts.allSatisfy({ modifiers[$0] != nil }) else {
                throw Refusal("Unknown key or modifier: \(operands[0]).")
            }
            let flags = parts.reduce(into: CGEventFlags()) { $0.formUnion(modifiers[$1]!) }
            try key(code, flags: flags, child: child, source: source)
        } else {
            guard let id = CGWindowID(operands[0]),
                  let x = Double(operands[1]), let y = Double(operands[2]),
                  let window = try ownedWindows().first(where: { $0.1.number == id })?.1,
                  x >= 0, y >= 0, x < window.bounds.width, y < window.bounds.height else {
                throw Refusal("Click is outside the selected audited app window.")
            }
            let position = CGPoint(x: window.bounds.minX + x, y: window.bounds.minY + y)
            var hit: AXUIElement?
            if AXUIElementCopyElementAtPosition(app, Float(position.x), Float(position.y),
                                                &hit) == .success,
               let hit {
                var owner = pid_t()
                guard AXUIElementGetPid(hit, &owner) == .success, owner == pid else {
                    throw Refusal("Click target does not belong to the audited app.")
                }
                guard !strings(hit).contains(where: { !$0.isEmpty }) else {
                    throw Refusal("Use the Accessibility label for this control.")
                }
            }
            for kind in [CGEventType.leftMouseDown, .leftMouseUp] {
                try child.verify()
                guard let event = CGEvent(mouseEventSource: source, mouseType: kind,
                                          mouseCursorPosition: position, mouseButton: .left) else {
                    throw Refusal("Could not create a mouse event.")
                }
                event.setIntegerValueField(.mouseEventClickState, value: 1)
                event.setIntegerValueField(.mouseEventWindowUnderMousePointer, value: Int64(id))
                event.setIntegerValueField(.mouseEventWindowUnderMousePointerThatCanHandleThisEvent,
                                           value: Int64(id))
                event.postToPid(pid)
                usleep(40_000)
            }
        }
    default:
        throw Refusal("Unknown driver command or wrong argument count: \(command).")
    }
}

do {
    try run(Array(CommandLine.arguments.dropFirst()))
} catch {
    FileHandle.standardError.write(Data("ERROR: \(error)\n".utf8))
    exit(2)
}
