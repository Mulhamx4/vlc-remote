import Foundation

/// The page server's state and routing: the settings, which player the page controls, and the
/// last action (which everyone on the page sees). The window and the console mode are thin
/// front-ends over this.
///
/// The page talks to this server and this server talks to VLC, so the VLC password never leaves
/// the Mac and only the actions in `VLCController.actions` / `volumeSteps` can be triggered.
final class Remote {
    /// Skipping through a playlist; only allowed when the host turns it on (`allow_tracks`).
    private static let trackActions: Set<String> = ["next", "prev"]

    let store: ConfigStore
    let vlc: VLCController
    let nowPlaying = NowPlaying()
    private let server = HTTPServer()
    private let page: Data
    private let icon: Data
    private let lock = NSLock()
    private var player: Player
    private var allowTracks: Bool
    private var requireName: Bool
    private var mediaApp: String?
    private var closing = false
    private var last: JSON?
    /// `onAction(who, action)` runs after each action the page triggers successfully.
    var onAction: ((String, String) -> Void)?

    init(store: ConfigStore) {
        self.store = store
        vlc = VLCController(store: store)
        let config = store.config
        player = config.player
        allowTracks = config.allow_tracks
        requireName = config.require_name
        mediaApp = config.media_app
        func resource(_ name: String, _ ext: String) -> Data {
            Bundle.main.url(forResource: name, withExtension: ext).flatMap { try? Data(contentsOf: $0) } ?? Data()
        }
        page = resource("index", "html")
        icon = resource("icon-256", "png")
        server.handler = { [unowned self] request, reply in handle(request, reply) }
        if config.player == .system { nowPlaying.start() }
    }

    func start(completion: @escaping (BindError?) -> Void) {
        let config = store.config
        server.start(host: config.host, port: config.port, completion: completion)
    }

    func stop() {
        server.stop()
        nowPlaying.stop()
    }

    // MARK: State the window changes while the server runs

    var currentPlayer: Player { lock.lock(); defer { lock.unlock() }; return player }

    func setPlayer(_ next: Player) {
        lock.lock(); player = next; lock.unlock()
        // The helper process only runs while "any player" is on.
        if next == .system { nowPlaying.start() } else { nowPlaying.stop() }
    }

    func setAllowTracks(_ value: Bool) { lock.lock(); allowTracks = value; lock.unlock() }
    func setRequireName(_ value: Bool) { lock.lock(); requireName = value; lock.unlock() }
    func setMediaApp(_ value: String?) { lock.lock(); mediaApp = value; lock.unlock() }
    var pinnedApp: String? { lock.lock(); defer { lock.unlock() }; return mediaApp }

    /// From now on the page is told that the host closed the app.
    func setClosing() { lock.lock(); closing = true; lock.unlock() }

    /// The status of whichever player the page controls right now.
    func status(completion: @escaping (JSON) -> Void) {
        switch currentPlayer {
        case .vlc: vlc.status(completion: completion)
        case .system: completion(nowPlaying.status(pinned: pinnedApp))
        }
    }

    /// Adds what every reply to the page carries: the player in use, the host's choices and the last action.
    private func annotated(_ status: JSON) -> JSON {
        lock.lock(); defer { lock.unlock() }
        var out = status
        out["player"] = player.rawValue
        out["tracks"] = allowTracks
        out["nameRequired"] = requireName
        out["last"] = last ?? NSNull()
        return out
    }

    // MARK: Routing

    private func jsonResponse(_ code: Int, _ body: JSON) -> HTTPResponse {
        HTTPResponse(status: code, headers: ["Content-Type": "application/json", "Cache-Control": "no-store"],
                     body: jsonData(body))
    }

    private func handle(_ request: HTTPRequest, _ reply: @escaping (HTTPResponse) -> Void) {
        let route = request.path.split(separator: "?", maxSplits: 1, omittingEmptySubsequences: false).first.map(String.init) ?? "/"
        let method = request.method
        let authorized = keysMatch(request.headers["x-key"] ?? "", store.config.access_key)
        lock.lock(); let isClosing = closing; lock.unlock()

        if method == "GET" || method == "HEAD", route == "/" || route == "/index.html" {
            return reply(HTTPResponse(status: 200, headers: [
                "Content-Type": "text/html; charset=utf-8", "Cache-Control": "no-store",
                "X-Content-Type-Options": "nosniff", "Referrer-Policy": "no-referrer",
            ], body: page))
        }
        // The host is closing the app: say so instead of controlling anything.
        if isClosing, route.hasPrefix("/api/") { return reply(jsonResponse(503, ["ok": false, "error": "host_closed"])) }
        // Artwork for the lock screen / notification media controls on the friends' devices.
        if method == "GET", route == "/icon.png" {
            return reply(HTTPResponse(status: 200, headers: ["Content-Type": "image/png", "Cache-Control": "max-age=86400"], body: icon))
        }
        if method == "GET", route == "/api/status" {
            guard authorized else { return reply(jsonResponse(401, ["ok": false, "error": "unauthorized"])) }
            return status { reply(self.jsonResponse(200, self.annotated($0))) }
        }
        if method == "POST" {
            guard authorized else { return reply(jsonResponse(401, ["ok": false, "error": "unauthorized"])) }
            let action = route.hasPrefix("/api/") ? String(route.dropFirst(5)) : route
            return runAction(action, request, reply)
        }
        reply(jsonResponse(404, ["ok": false, "error": "not_found"]))
    }

    private func runAction(_ action: String, _ request: HTTPRequest, _ reply: @escaping (HTTPResponse) -> Void) {
        guard VLCController.actions[action] != nil || VLCController.volumeSteps[action] != nil else {
            return reply(jsonResponse(404, ["ok": false, "error": "unknown_action"]))
        }
        // The host can require a name, so everyone sees who did what.
        let who = cleanName(request.headers["x-name"] ?? "")
        lock.lock(); let needName = requireName, tracksAllowed = allowTracks; lock.unlock()
        if who.isEmpty && needName { return reply(jsonResponse(400, ["ok": false, "error": "name_required"])) }
        if Self.trackActions.contains(action) && !tracksAllowed {
            return reply(jsonResponse(403, ["ok": false, "error": "tracks_disabled"]))
        }
        let finished: (JSON) -> Void = { status in
            if isOK(status) {
                let at = Int(Date().timeIntervalSince1970)
                self.lock.lock(); self.last = ["who": who, "action": action, "at": at]; self.lock.unlock()
                self.onAction?(who, action)
            }
            reply(self.jsonResponse(200, self.annotated(status)))
        }
        switch currentPlayer {
        case .system: nowPlaying.act(action, pinned: pinnedApp, completion: finished)
        case .vlc: vlc.act(action, completion: finished)
        }
    }
}
