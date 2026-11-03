import AppKit
import Foundation

/// What happened when making sure VLC is up, or when opening a video in it.
enum VlcLaunch {
    case reused(filesIgnored: Bool)
    case started, opened, wrongPassword, notFound
    case failed(String)
    case notAnswering
}

/// VLC's web interface: status/commands (`/requests/status.json`) and starting the VLC we control.
final class VLCController {
    /// What the page may ask for -> VLC web-interface query. Nothing else is forwarded.
    static let actions: [String: [(String, String)]] = [
        "play": [("command", "pl_forceresume")],
        "pause": [("command", "pl_forcepause")],
        "back60": [("command", "seek"), ("val", "-60S")],
        "back10": [("command", "seek"), ("val", "-10S")],
        "fwd10": [("command", "seek"), ("val", "+10S")],
        "fwd60": [("command", "seek"), ("val", "+60S")],
        "next": [("command", "pl_next")],
        "prev": [("command", "pl_previous")],
    ]
    /// VLC's volume scale is 0..512 where 256 is 100%; never let the page go above 100%.
    static let volumeSteps: [String: Int] = ["vol_up": 20, "vol_down": -20]
    static let volumeMax = 256

    private let session: URLSession = {
        let configuration = URLSessionConfiguration.ephemeral
        configuration.timeoutIntervalForRequest = 3
        configuration.timeoutIntervalForResource = 3
        configuration.httpMaximumConnectionsPerHost = 2
        configuration.connectionProxyDictionary = [:]
        return URLSession(configuration: configuration)
    }()
    private let store: ConfigStore
    private let lock = NSLock()
    private var started: ManagedChild?

    init(store: ConfigStore) { self.store = store }

    // MARK: Status and commands

    func status(_ params: [(String, String)] = [], completion: @escaping (JSON) -> Void) {
        let config = store.config
        var text = config.vlc_url
        while text.hasSuffix("/") { text.removeLast() }
        text += "/requests/status.json"
        if !params.isEmpty {
            text += "?" + params.map { "\(urlEncode($0.0))=\(urlEncode($0.1))" }.joined(separator: "&")
        }
        guard let url = URL(string: text) else { return completion(["ok": false, "error": "vlc_down"]) }
        var request = URLRequest(url: url)
        let auth = Data(":\(config.vlc_password)".utf8).base64EncodedString()
        request.setValue("Basic \(auth)", forHTTPHeaderField: "Authorization")
        session.dataTask(with: request) { data, response, _ in
            if (response as? HTTPURLResponse)?.statusCode == 401 {
                return completion(["ok": false, "error": "vlc_auth"])
            }
            guard let data, let object = (try? JSONSerialization.jsonObject(with: data)) as? JSON else {
                return completion(["ok": false, "error": "vlc_down"])
            }
            let meta = ((object["information"] as? JSON)?["category"] as? JSON)?["meta"] as? JSON ?? [:]
            let title = [meta["title"], meta["filename"]].compactMap { $0 as? String }.first { !$0.isEmpty } ?? ""
            completion([
                "ok": true,
                "state": object["state"] ?? "stopped",
                "time": object["time"] ?? 0,
                "length": object["length"] ?? 0,
                "volume": object["volume"] ?? 0,
                "title": title,
                "source": "VLC",
                "can": ["seek": true, "volume": true, "next": true, "prev": true],
            ])
        }.resume()
    }

    /// For code that already runs on a background thread (starting VLC).
    func statusSync(_ params: [(String, String)] = []) -> JSON {
        var result: JSON = ["ok": false, "error": "vlc_down"]
        let done = DispatchSemaphore(value: 0)
        status(params) { result = $0; done.signal() }
        done.wait()
        return result
    }

    /// Runs one of the page's actions in VLC and returns VLC's new status.
    func act(_ action: String, completion: @escaping (JSON) -> Void) {
        if let step = Self.volumeSteps[action] {
            status { current in
                guard isOK(current) else { return completion(current) }
                let volume = (current["volume"] as? NSNumber)?.intValue ?? 0
                let target = min(max(volume + step, 0), Self.volumeMax)
                self.status([("command", "volume"), ("val", String(target))]) { var reply = $0
                    // VLC applies the volume a moment later, so its reply still has the old one.
                    if isOK(reply) { reply["volume"] = target }
                    completion(reply)
                }
            }
        } else if let params = Self.actions[action] {
            status(params, completion: completion)
        }
    }

    // MARK: Starting VLC

    func findVLC() -> String? {
        var candidates = [store.config.vlc_path, "/Applications/VLC.app/Contents/MacOS/VLC",
                          NSHomeDirectory() + "/Applications/VLC.app/Contents/MacOS/VLC"]
        if let app = NSWorkspace.shared.urlForApplication(withBundleIdentifier: "org.videolan.vlc") {
            candidates.append(app.appendingPathComponent("Contents/MacOS/VLC").path)
        }
        return candidates.first { FileManager.default.isExecutableFile(atPath: $0) }
    }

    var isInstalled: Bool { findVLC() != nil }

    var brewPath: String? { Tunnel.brewPath }

    /// Installs VLC with Homebrew when it is there; otherwise the window offers the website.
    func install() -> Result<Void, AppError> {
        guard let brew = brewPath else { return .failure(AppError("Homebrew is not installed")) }
        let result = runCapturing(brew, ["install", "--cask", "vlc"], environment: brewEnvironment)
        return isInstalled ? .success(()) : .failure(AppError(result.ok ? "VLC was not found afterwards" : result.tail))
    }

    /// Make sure a VLC with the web interface is up, starting one (with `files`) if needed.
    /// Blocking: call it from a background thread.
    func ensure(files: [String]) -> VlcLaunch {
        let current = statusSync()
        if isOK(current) { return .reused(filesIgnored: !files.isEmpty) }
        if current["error"] as? String == "vlc_auth" { return .wrongPassword }
        guard let executable = findVLC() else { return .notFound }
        let config = store.config
        let (host, port) = hostAndPort(config.vlc_url)
        let arguments = ["--extraintf", "http", "--http-host", host, "--http-port", String(port),
                         "--http-password", config.vlc_password] + files
        guard let child = ManagedChild(executable: executable, arguments: arguments, captureLog: false) else {
            return .failed(executable)
        }
        lock.lock(); started = child; lock.unlock()
        for _ in 0..<20 {
            sleepMs(500)
            if isOK(statusSync()) { return .started }
        }
        return .notAnswering
    }

    /// Opens a video in the VLC we control, starting VLC with it when it is not running.
    func open(video path: String) -> VlcLaunch {
        let uri = URL(fileURLWithPath: path).absoluteString
        if isOK(statusSync()) {
            let reply = statusSync([("command", "in_play"), ("input", uri)])
            return isOK(reply) ? .opened : .failed("VLC did not take the file")
        }
        let outcome = ensure(files: [path])
        if case .started = outcome { return .opened }
        return outcome
    }

    /// Closes the VLC this app started: first the normal way (so VLC keeps its settings),
    /// then by force after 3 seconds. A VLC that was already running is left alone.
    func closeStarted() {
        lock.lock(); let child = started; started = nil; lock.unlock()
        guard let child, child.isRunning else { return }
        if child.pid > 0, let app = NSRunningApplication(processIdentifier: child.pid) { app.terminate() }
        else { kill(child.pid, SIGTERM) }
        if !child.waitUntilExit(timeout: 3) { child.forceKill() }
        child.stop()
    }
}
