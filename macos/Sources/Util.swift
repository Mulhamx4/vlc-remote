import Foundation

typealias JSON = [String: Any]

/// Percent-encodes everything except unreserved characters (so "+10S" becomes "%2B10S").
func urlEncode(_ text: String) -> String {
    var out = ""
    for byte in text.utf8 {
        switch byte {
        case UInt8(ascii: "A")...UInt8(ascii: "Z"), UInt8(ascii: "a")...UInt8(ascii: "z"),
             UInt8(ascii: "0")...UInt8(ascii: "9"), UInt8(ascii: "-"), UInt8(ascii: "_"),
             UInt8(ascii: "."), UInt8(ascii: "~"):
            out.append(Character(UnicodeScalar(byte)))
        default:
            out += String(format: "%%%02X", byte)
        }
    }
    return out
}

func percentDecode(_ text: String) -> [UInt8] {
    func hex(_ byte: UInt8) -> UInt8? {
        switch byte {
        case UInt8(ascii: "0")...UInt8(ascii: "9"): return byte - UInt8(ascii: "0")
        case UInt8(ascii: "a")...UInt8(ascii: "f"): return byte - UInt8(ascii: "a") + 10
        case UInt8(ascii: "A")...UInt8(ascii: "F"): return byte - UInt8(ascii: "A") + 10
        default: return nil
        }
    }
    let bytes = Array(text.utf8)
    var out: [UInt8] = []
    var i = 0
    while i < bytes.count {
        if bytes[i] == UInt8(ascii: "%"), i + 2 < bytes.count, let hi = hex(bytes[i + 1]), let lo = hex(bytes[i + 2]) {
            out.append(hi << 4 | lo)
            i += 3
        } else {
            out.append(bytes[i])
            i += 1
        }
    }
    return out
}

/// The name the page sends (percent-encoded), without control characters and at most 20 long.
func cleanName(_ raw: String) -> String {
    let decoded = String(decoding: percentDecode(raw), as: UTF8.self)
    let name = String(decoded.unicodeScalars.filter { !CharacterSet.controlCharacters.contains($0) })
    return String(name.trimmingCharacters(in: .whitespacesAndNewlines).prefix(20))
}

/// Compares the whole key every time so the response time does not hint at how much matched.
func keysMatch(_ sent: String, _ expected: String) -> Bool {
    let a = Array(sent.utf8), b = Array(expected.utf8)
    guard a.count == b.count else { return false }
    var diff: UInt8 = 0
    for (x, y) in zip(a, b) { diff |= x ^ y }
    return diff == 0
}

/// The quick-tunnel address in a cloudflared log line. cloudflared also logs
/// https://api.trycloudflare.com/... when something fails; that is not our link.
func tunnelLink(_ line: String) -> String? {
    let suffix = ".trycloudflare.com"
    var rest = Substring(line)
    while let start = rest.range(of: "https://") {
        rest = rest[start.upperBound...]
        let host = String(rest.prefix { $0.isASCII && ($0.isLetter || $0.isNumber || $0 == "-" || $0 == ".") })
        if host.hasSuffix(suffix) {
            let name = host.dropLast(suffix.count)
            if !name.isEmpty, !name.contains("."), name != "api" { return "https://" + host }
        }
    }
    return nil
}

func hostAndPort(_ url: String) -> (String, Int) {
    let rest = url.components(separatedBy: "://").last ?? url
    let authority = rest.split(separator: "/", maxSplits: 1, omittingEmptySubsequences: false).first.map(String.init) ?? rest
    if let colon = authority.lastIndex(of: ":") {
        return (String(authority[..<colon]), Int(authority[authority.index(after: colon)...]) ?? 8080)
    }
    return (authority, 8080)
}

func nowHMS() -> String {
    let f = DateFormatter()
    f.dateFormat = "HH:mm:ss"
    f.locale = Locale(identifier: "en_US_POSIX")
    return f.string(from: Date())
}

func jsonData(_ value: Any) -> Data {
    (try? JSONSerialization.data(withJSONObject: value)) ?? Data("{}".utf8)
}

func isOK(_ status: JSON) -> Bool { status["ok"] as? Bool == true }

@discardableResult
func run(_ path: String, _ args: [String], input: String? = nil) -> Bool {
    let process = Process()
    process.executableURL = URL(fileURLWithPath: path)
    process.arguments = args
    process.standardOutput = FileHandle.nullDevice
    process.standardError = FileHandle.nullDevice
    let pipe = input != nil ? Pipe() : nil
    process.standardInput = pipe ?? FileHandle.nullDevice
    do { try process.run() } catch { return false }
    if let pipe, let input {
        pipe.fileHandleForWriting.write(Data(input.utf8))
        try? pipe.fileHandleForWriting.close()
    }
    process.waitUntilExit()
    return process.terminationStatus == 0
}

/// Runs a program and keeps its output (stdout and stderr together), for tools whose
/// messages are worth showing when they fail.
func runCapturing(_ path: String, _ args: [String], environment: [String: String]? = nil) -> (ok: Bool, output: String, tail: String) {
    let process = Process()
    process.executableURL = URL(fileURLWithPath: path)
    process.arguments = args
    if let environment { process.environment = ProcessInfo.processInfo.environment.merging(environment) { $1 } }
    let pipe = Pipe()
    process.standardOutput = pipe
    process.standardError = pipe
    process.standardInput = FileHandle.nullDevice
    do { try process.run() } catch { return (false, "", error.localizedDescription) }
    let data = pipe.fileHandleForReading.readDataToEndOfFile()
    process.waitUntilExit()
    let output = String(decoding: data, as: UTF8.self)
    let tail = output.split(separator: "\n").last.map { String($0.prefix(200)) } ?? ""
    return (process.terminationStatus == 0, output, tail)
}

/// Homebrew run from an app opened in Finder: its own folders on PATH, and no slow self-update.
let brewEnvironment = [
    "PATH": "/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin",
    "HOMEBREW_NO_AUTO_UPDATE": "1",
    "HOMEBREW_NO_INSTALL_CLEANUP": "1",
    "HOMEBREW_NO_ENV_HINTS": "1",
]

func copyToClipboard(_ text: String) -> Bool { run("/usr/bin/pbcopy", [], input: text) }
func openURL(_ url: String) { run("/usr/bin/open", [url]) }
func openFolder(_ url: URL) { run("/usr/bin/open", [url.path]) }

func sleepMs(_ ms: Int) { Thread.sleep(forTimeInterval: Double(ms) / 1000) }

/// A child process that macOS ends together with this app, however the app ends.
/// The child runs under a tiny /bin/sh that blocks on a pipe (no polling, no CPU); when the
/// app exits or is killed the pipe closes and the shell stops the child.
final class ManagedChild {
    private let process = Process()
    private let keepAlive = Pipe()
    private let stdout = Pipe()
    let stderr = Pipe()
    private(set) var pid: pid_t = 0
    var onExit: (() -> Void)?

    /// `captureLog`: expose the child's stderr (cloudflared logs its link there); otherwise silent.
    init?(executable: String, arguments: [String], captureLog: Bool) {
        let redirect = captureLog ? ">/dev/null" : ">/dev/null 2>&1"
        let script = """
        "$0" "$@" \(redirect) </dev/null & c=$!
        echo $c
        ( read _; kill -TERM $c 2>/dev/null ) <&0 &
        wait $c
        kill $! 2>/dev/null
        """
        process.executableURL = URL(fileURLWithPath: "/bin/sh")
        process.arguments = ["-c", script, executable] + arguments
        process.standardInput = keepAlive
        process.standardOutput = stdout
        process.standardError = captureLog ? stderr : FileHandle.nullDevice
        process.terminationHandler = { [weak self] _ in self?.onExit?() }
        do { try process.run() } catch { return nil }
        let line = stdout.fileHandleForReading.availableData
        pid = pid_t(String(decoding: line, as: UTF8.self).trimmingCharacters(in: .whitespacesAndNewlines)) ?? 0
    }

    var isRunning: Bool { process.isRunning }

    /// Closing the pipe makes the shell stop the child.
    func stop() {
        onExit = nil
        try? keepAlive.fileHandleForWriting.close()
        if pid > 0 { kill(pid, SIGTERM) }
    }

    func waitUntilExit(timeout: TimeInterval) -> Bool {
        let end = Date().addingTimeInterval(timeout)
        while process.isRunning, Date() < end { sleepMs(100) }
        return !process.isRunning
    }

    func forceKill() { if pid > 0 { kill(pid, SIGKILL) } }
}
