import AppKit
import Combine

enum TunnelState: Equatable {
    case starting
    case ready
    case missing
    case installing(mb: Int)
    case installFailed(String)
    case failed(String)
    case installed, off, closed
}

enum NoteKind {
    case info, ok, warn, err

    var symbol: String {
        switch self {
        case .info: return "info.circle.fill"
        case .ok: return "checkmark.circle.fill"
        case .warn: return "exclamationmark.triangle.fill"
        case .err: return "xmark.octagon.fill"
        }
    }
}

/// A message under the VLC controls: kind, string key and its parameters.
struct LaunchNote: Equatable {
    var kind: NoteKind
    var key: String
    var detail: String?
    var filesIgnored = false
    var offerInstall = false
}

struct PlayerStatus: Equatable {
    var ok = false
    var error = ""
    var state = "stopped"
    var time = 0.0
    var length = 0.0
    var title = ""
    var source = ""
    var app = ""

    init() {}

    init(_ json: JSON) {
        ok = isOK(json)
        error = json["error"] as? String ?? ""
        state = json["state"] as? String ?? "stopped"
        time = (json["time"] as? NSNumber)?.doubleValue ?? 0
        length = (json["length"] as? NSNumber)?.doubleValue ?? 0
        title = json["title"] as? String ?? ""
        source = json["source"] as? String ?? ""
        app = json["app"] as? String ?? ""
    }
}

struct LogEntry: Identifiable, Equatable {
    let id = UUID()
    let time: String
    let who: String
    let action: String
}

struct MediaApp: Identifiable, Equatable {
    let id: String
    let name: String
    let title: String
    let playing: Bool
}

/// Everything the window shows, and what its controls do. Updated on the main thread only.
final class AppModel: ObservableObject {
    @Published var language: String
    @Published var player: Player
    @Published var serverRunning = false
    @Published var fatal: String?
    @Published var tunnel = TunnelState.starting
    @Published var link: String?
    @Published var copiedAt: Date?
    @Published var status = PlayerStatus()
    @Published var apps: [MediaApp] = []
    @Published var pinned: String?
    @Published var launch: LaunchNote?
    @Published var log: [LogEntry] = []
    @Published var allowTracks: Bool
    @Published var requireName: Bool
    @Published var vlcPassword: String
    /// View state that SwiftUI's @State would hold (its macro is not in the command line tools).
    @Published var justCopied = false
    @Published var passwordDraft = ""
    @Published var showPassword = false
    let hasBrew = Tunnel.brewPath != nil

    let options: Options
    private let store: ConfigStore
    private let remote: Remote
    private let tunnelProcess = Tunnel()
    private var timer: DispatchSourceTimer?
    private var activity: NSObjectProtocol?
    private var started = false
    private var installingTunnel = false
    private var installingVLC = false
    private var quitting = false
    private var pendingFiles: [String]
    private var refreshing = false
    private var iconCache: [String: NSImage] = [:]

    init(options: Options) throws {
        self.options = options
        pendingFiles = options.files
        let config = try ConfigFile.load()
        store = ConfigStore(config)
        remote = Remote(store: store)
        language = config.language
        player = config.player
        pinned = config.media_app
        allowTracks = config.allow_tracks
        requireName = config.require_name
        vlcPassword = config.vlc_password
        store.onSaveError = { [weak self] detail in
            DispatchQueue.main.async { self?.fatal = self?.t("fatal_settings", ["detail": detail]) }
        }
        remote.onAction = { [weak self] who, action in
            DispatchQueue.main.async {
                guard let self else { return }
                self.log.insert(LogEntry(time: nowHMS(), who: who, action: action), at: 0)
                if self.log.count > 50 { self.log.removeLast() }
            }
        }
        remote.nowPlaying.onChange = { [weak self] in DispatchQueue.main.async { self?.refresh() } }
    }

    // MARK: Language

    var isArabic: Bool { Strings.isArabic(language) }

    func t(_ key: String, _ params: [String: Any] = [:]) -> String { Strings.text(key, language: language, params) }

    func setLanguage(_ value: String) {
        language = value
        store.update { $0.language = value }
        // The system's own menus follow the app's language from the next launch.
        if value == "auto" { UserDefaults.standard.removeObject(forKey: "AppleLanguages") }
        else { UserDefaults.standard.set([value], forKey: "AppleLanguages") }
    }

    // MARK: Start-up

    /// Starts the page server, VLC (in VLC mode) and the tunnel, then keeps the status fresh.
    func start() {
        guard !started else { return }
        started = true
        // The server must answer friends while the window is hidden or covered, so the system
        // must not put the app to sleep (App Nap). Idle CPU stays at zero.
        activity = ProcessInfo.processInfo.beginActivity(
            options: [.userInitiatedAllowingIdleSystemSleep], reason: "Serving the friends page")
        remote.start { [weak self] error in
            DispatchQueue.main.async {
                guard let self else { return }
                switch error {
                case .inUse(let port): self.fatal = self.t("fatal_port_in_use", ["port": port])
                case .other(let detail): self.fatal = self.t("fatal_server", ["detail": detail])
                case nil:
                    self.serverRunning = true
                    self.afterServerUp()
                }
            }
        }
    }

    private func afterServerUp() {
        if player == .vlc && !options.noVLC {
            let files = pendingFiles
            pendingFiles = []
            launchVLC(files: files)
        } else if let first = pendingFiles.first {
            pendingFiles = []
            setPlayer(.vlc)
            open(video: first)
        }
        if options.noTunnel { tunnel = .off } else { startTunnel() }
        let timer = DispatchSource.makeTimerSource(queue: .main)
        timer.schedule(deadline: .now() + 1, repeating: 1, leeway: .milliseconds(300))
        timer.setEventHandler { [weak self] in self?.refresh() }
        timer.resume()
        self.timer = timer
        refresh()
    }

    // MARK: Tunnel

    func startTunnel() {
        tunnel = .starting
        link = nil
        let config = store.config
        let started = tunnelProcess.start(port: config.port, key: config.access_key, onLink: { [weak self] url in
            let copied = copyToClipboard(url)
            DispatchQueue.main.async {
                guard let self else { return }
                self.link = url
                self.tunnel = .ready
                if copied { self.copiedAt = Date() }
            }
        }, onEnded: { [weak self] detail in
            DispatchQueue.main.async {
                guard let self, !self.quitting else { return }
                self.link = nil
                self.tunnel = detail.map { .failed($0) } ?? .closed
            }
        })
        if !started { tunnel = .missing }
    }

    /// A new link (cloudflared gives a new address each time).
    func restartTunnel() {
        tunnelProcess.stop()
        startTunnel()
    }

    func installTunnel() {
        guard !installingTunnel else { return }
        installingTunnel = true
        tunnel = .installing(mb: 0)
        DispatchQueue.global().async {
            let result = Tunnel.install { mb in DispatchQueue.main.async { self.tunnel = .installing(mb: mb) } }
            DispatchQueue.main.async {
                self.installingTunnel = false
                switch result {
                case .success: if self.options.noTunnel { self.tunnel = .installed } else { self.startTunnel() }
                case .failure(let error): self.tunnel = .installFailed("\(error)")
                }
            }
        }
    }

    func copyLink() {
        guard let link, copyToClipboard(link) else { return }
        copiedAt = Date()
        justCopied = true
        DispatchQueue.main.asyncAfter(deadline: .now() + 1.5) { self.justCopied = false }
    }

    func openPage() { NSWorkspace.shared.open(URL(string: store.config.localLink)!) }

    // MARK: Status (refreshed only while the window can be seen)

    private var windowVisible: Bool {
        NSApp.windows.contains { $0.isVisible && $0.occlusionState.contains(.visible) && $0.canBecomeMain }
    }

    func refresh() {
        guard serverRunning, !quitting, !refreshing, windowVisible else { return }
        refreshing = true
        let asked = player
        remote.status { [weak self] json in
            DispatchQueue.main.async {
                guard let self else { return }
                self.refreshing = false
                guard asked == self.player else { return }
                let next = PlayerStatus(json)
                if next != self.status { self.status = next }
                if asked == .system {
                    let list = self.remote.nowPlaying.apps().map { MediaApp(id: $0.id, name: $0.name, title: $0.title, playing: $0.playing) }
                    if list != self.apps { self.apps = list }
                }
            }
        }
    }

    /// The icon of the app that plays (from its bundle id), VLC's for VLC.
    func icon(for status: PlayerStatus) -> NSImage? {
        let bundle = player == .vlc ? "org.videolan.vlc" : status.app
        guard status.ok, !bundle.isEmpty else { return nil }
        if let cached = iconCache[bundle] { return cached }
        guard let url = NSWorkspace.shared.urlForApplication(withBundleIdentifier: bundle) else { return nil }
        let image = NSWorkspace.shared.icon(forFile: url.path)
        iconCache[bundle] = image
        return image
    }

    // MARK: Player

    func setPlayer(_ next: Player) {
        guard next != player || remote.currentPlayer != next else { return }
        player = next
        status = PlayerStatus()
        launch = nil
        store.update { $0.player = next }
        remote.setPlayer(next)
        if next == .vlc && !options.noVLC && serverRunning { launchVLC(files: []) }
        refresh()
    }

    func setPinned(_ id: String?) {
        pinned = id
        store.update { $0.media_app = id }
        remote.setMediaApp(id)
        refresh()
    }

    // MARK: VLC

    var vlcInstalled: Bool { remote.vlc.isInstalled }

    private func launchVLC(files: [String]) {
        launch = LaunchNote(kind: .info, key: "launch_starting")
        DispatchQueue.global().async {
            let outcome = self.remote.vlc.ensure(files: files)
            DispatchQueue.main.async { self.show(outcome) }
        }
    }

    func open(video path: String) {
        launch = LaunchNote(kind: .info, key: "launch_opening")
        DispatchQueue.global().async {
            let outcome = self.remote.vlc.open(video: path)
            DispatchQueue.main.async { self.show(outcome) }
        }
    }

    /// Files dropped on the app or its Dock icon: a video means VLC.
    func openFiles(_ paths: [String]) {
        guard serverRunning else { pendingFiles += paths; return }
        if player != .vlc { setPlayer(.vlc) }
        if let first = paths.first { open(video: first) }
    }

    private func show(_ outcome: VlcLaunch) {
        switch outcome {
        case .reused(let ignored): launch = LaunchNote(kind: .info, key: "launch_reused", filesIgnored: ignored)
        case .started: launch = LaunchNote(kind: .ok, key: "launch_started")
        case .opened: launch = LaunchNote(kind: .ok, key: "launch_opened")
        case .wrongPassword: launch = LaunchNote(kind: .err, key: "launch_wrong_password")
        case .notFound: launch = LaunchNote(kind: .warn, key: "launch_not_found", offerInstall: true)
        case .failed(let detail): launch = LaunchNote(kind: .err, key: "launch_failed", detail: detail)
        case .notAnswering: launch = LaunchNote(kind: .warn, key: "launch_not_answering")
        }
    }

    func installVLC() {
        guard !installingVLC else { return }
        installingVLC = true
        launch = LaunchNote(kind: .info, key: "launch_installing_vlc")
        DispatchQueue.global().async {
            let result = self.remote.vlc.install()
            DispatchQueue.main.async {
                self.installingVLC = false
                switch result {
                case .success: self.launchVLC(files: [])
                case .failure(let error):
                    self.launch = LaunchNote(kind: .err, key: "launch_install_vlc_failed", detail: "\(error)", offerInstall: true)
                }
            }
        }
    }

    func pickVideo() {
        let panel = NSOpenPanel()
        panel.title = t("pick_title")
        panel.canChooseDirectories = false
        panel.allowsMultipleSelection = false
        panel.allowedContentTypes = [.movie, .audio, .audiovisualContent]
        if let window = NSApp.keyWindow {
            panel.beginSheetModal(for: window) { [weak self] response in
                if response == .OK, let url = panel.url { self?.open(video: url.path) }
            }
        } else if panel.runModal() == .OK, let url = panel.url {
            open(video: url.path)
        }
    }

    // MARK: Settings

    func setAllowTracks(_ value: Bool) {
        allowTracks = value
        store.update { $0.allow_tracks = value }
        remote.setAllowTracks(value)
    }

    func setRequireName(_ value: Bool) {
        requireName = value
        store.update { $0.require_name = value }
        remote.setRequireName(value)
    }

    func setVLCPassword(_ value: String) {
        let password = value.trimmingCharacters(in: .whitespaces)
        guard !password.isEmpty, password != store.config.vlc_password else { return }
        vlcPassword = password
        store.update { $0.vlc_password = password }
    }

    func openSettingsFolder() {
        NSWorkspace.shared.activateFileViewerSelecting([ConfigFile.url])
    }

    // MARK: Quitting

    /// Quitting ends everything: the friends page is told first, then the tunnel and the VLC
    /// this app started are closed. `done` runs when the app may exit.
    func quit(_ done: @escaping () -> Void) {
        guard !quitting else { return }
        quitting = true
        timer?.cancel()
        remote.setClosing()
        NSApp.windows.forEach { $0.orderOut(nil) }
        // The page polls every 2 s, so keep answering "the host closed the app" a bit longer.
        let delay = serverRunning ? 2.6 : 0
        DispatchQueue.global().asyncAfter(deadline: .now() + delay) {
            self.tunnelProcess.stop()
            self.remote.stop()
            self.remote.vlc.closeStarted()
            DispatchQueue.main.async(execute: done)
        }
    }
}
