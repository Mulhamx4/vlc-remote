import CoreAudio
import Foundation

/// "Any player": whatever macOS shows as Now Playing (YouTube in a browser, Spotify, Music, ...).
///
/// macOS 15.4+ only lets Apple-signed processes talk to the private MediaRemote framework, so a
/// small helper library (`libmrhelper.dylib`) is loaded into /usr/bin/perl, which is allowed.
/// While this mode is on, one perl process streams a line of JSON whenever the state changes
/// (nothing is polled), and the status is computed from the last line. Commands are one-shot
/// perl runs. In VLC mode no process runs at all.
final class NowPlaying {
    struct Snapshot {
        var bundle = "", name = "", title = "", artist = ""
        var duration = 0.0, elapsed = 0.0, rate = 0.0
        var at = Date()
        var playing = false
        var has = false
    }

    private static let perlScript =
        #"use DynaLoader; my ($l,$f)=@ARGV; my $h=DynaLoader::dl_load_file($l,0) or exit 2; "#
        + #"my $s=DynaLoader::dl_find_symbol($h,$f) or exit 2; "#
        + #"my $x=DynaLoader::dl_install_xsub("main::$f",$s); &$x();"#

    // The MediaRemote command ids; 100 is this helper's own "seek".
    private enum Command: Int { case play = 0, pause = 1, next = 4, previous = 5, seek = 100 }

    private let lock = NSLock()
    private var snapshot: Snapshot?
    private var seenApps: [String: String] = [:]
    private var stream: Process?
    private var wanted = false
    private var restartDelay = 1.0
    /// Called (on a background queue) when the playing state or app changed.
    var onChange: (() -> Void)?

    private var helperPath: String? {
        let candidates = [Bundle.main.privateFrameworksURL?.appendingPathComponent("libmrhelper.dylib").path,
                          ProcessInfo.processInfo.environment["VLC_REMOTE_HELPER"]]
        return candidates.compactMap { $0 }.first { FileManager.default.fileExists(atPath: $0) }
    }

    // MARK: Streaming

    func start() {
        lock.lock(); defer { lock.unlock() }
        wanted = true
        guard stream == nil, let helper = helperPath else { return }
        let process = Process()
        process.executableURL = URL(fileURLWithPath: "/usr/bin/perl")
        process.arguments = ["-e", Self.perlScript, helper, "mrh_stream"]
        let out = Pipe()
        process.standardOutput = out
        process.standardError = FileHandle.nullDevice
        process.standardInput = FileHandle.nullDevice
        var buffer = Data()
        out.fileHandleForReading.readabilityHandler = { [weak self] handle in
            let data = handle.availableData
            if data.isEmpty { handle.readabilityHandler = nil; return }
            buffer.append(data)
            while let newline = buffer.firstIndex(of: 0x0A) {
                let line = buffer[..<newline]
                buffer.removeSubrange(...newline)
                self?.ingest(Data(line))
            }
        }
        process.terminationHandler = { [weak self] _ in self?.streamEnded() }
        do { try process.run(); stream = process } catch { stream = nil }
    }

    /// Stops the helper completely (VLC mode, or the app is closing).
    func stop() {
        lock.lock()
        wanted = false
        let process = stream
        stream = nil
        snapshot = nil
        lock.unlock()
        process?.terminationHandler = nil
        (process?.standardOutput as? Pipe)?.fileHandleForReading.readabilityHandler = nil
        process?.terminate()
    }

    private func streamEnded() {
        lock.lock()
        stream = nil
        let again = wanted
        let delay = restartDelay
        restartDelay = min(restartDelay * 2, 30)
        lock.unlock()
        if again {
            DispatchQueue.global(qos: .utility).asyncAfter(deadline: .now() + delay) { [weak self] in self?.start() }
        }
    }

    private func ingest(_ line: Data) {
        guard let object = (try? JSONSerialization.jsonObject(with: line)) as? JSON, object["error"] == nil else { return }
        func number(_ key: String) -> Double { (object[key] as? NSNumber)?.doubleValue ?? 0 }
        func text(_ key: String) -> String { object[key] as? String ?? "" }
        var next = Snapshot()
        next.bundle = text("bundle"); next.name = text("name")
        next.title = text("title"); next.artist = text("artist")
        next.duration = number("duration"); next.elapsed = number("elapsed"); next.rate = number("rate")
        next.at = Date(timeIntervalSince1970: number("at"))
        next.playing = number("playing") != 0
        next.has = number("has") != 0
        lock.lock()
        snapshot = next
        restartDelay = 1
        if !next.bundle.isEmpty { seenApps[next.bundle] = next.name.isEmpty ? next.bundle : next.name }
        lock.unlock()
        onChange?()
    }

    // MARK: Reading

    /// Apps seen playing since this mode started, for the window's "control" list.
    func apps() -> [(id: String, name: String, title: String, playing: Bool)] {
        lock.lock(); defer { lock.unlock() }
        return seenApps.sorted { $0.value.lowercased() < $1.value.lowercased() }.map { id, name in
            let current = snapshot?.bundle == id ? snapshot : nil
            return (id, name, current?.title ?? "", current?.playing ?? false)
        }
    }

    private func current(pinned: String?) -> (Snapshot?, String?) {
        lock.lock(); defer { lock.unlock() }
        if let pinned, !pinned.isEmpty {
            guard let snapshot, snapshot.bundle == pinned, snapshot.has || snapshot.playing else {
                return (nil, "media_pinned_missing")
            }
            return (snapshot, nil)
        }
        guard let snapshot, snapshot.has || snapshot.playing else { return (nil, "media_none") }
        return (snapshot, nil)
    }

    private static func position(of s: Snapshot) -> Double {
        var position = s.elapsed
        // Apps report the position only now and then, so while playing it moves forward by the
        // time since the app last reported it.
        if s.playing { position += max(0, Date().timeIntervalSince(s.at)) * (s.rate > 0 ? s.rate : 1) }
        return s.duration > 0 ? min(max(position, 0), s.duration) : max(position, 0)
    }

    private func describe(_ s: Snapshot) -> JSON {
        let volume = SystemVolume.get().map { Int(($0 * Float(VLCController.volumeMax)).rounded()) }
        let title = s.title.isEmpty || s.artist.isEmpty ? s.title : "\(s.title) — \(s.artist)"
        let source = s.name.isEmpty ? s.bundle : s.name
        return [
            "ok": true,
            "state": s.playing ? "playing" : (s.has ? "paused" : "stopped"),
            "time": Int(Self.position(of: s)),
            "length": Int(s.duration),
            "volume": volume.map { $0 as Any } ?? NSNull(),
            "title": title,
            "source": source,
            "app": s.bundle,
            "can": ["seek": s.duration > 0, "volume": volume != nil, "next": true, "prev": true],
        ]
    }

    func status(pinned: String?) -> JSON {
        let (snapshot, error) = current(pinned: pinned)
        guard let snapshot else { return ["ok": false, "error": error ?? "media_none"] }
        return describe(snapshot)
    }

    // MARK: Actions

    /// Runs one of the page's actions on the playing app and returns the new status.
    func act(_ action: String, pinned: String?, completion: @escaping (JSON) -> Void) {
        let (snapshot, error) = current(pinned: pinned)
        guard let snapshot else { return completion(["ok": false, "error": error ?? "media_none"]) }
        let unsupported: JSON = ["ok": false, "error": "action_unsupported"]
        let finish: (Bool) -> Void = { done in
            guard done else { return completion(["ok": false, "error": "action_failed"]) }
            // Give the app a moment to apply it before reporting the new state.
            DispatchQueue.global(qos: .userInitiated).asyncAfter(deadline: .now() + 0.25) {
                completion(self.status(pinned: pinned))
            }
        }
        switch action {
        case "play", "pause":
            let wantPlaying = action == "play"
            // Asking a player to play while it already plays is refused by some apps, so a
            // request for the state it is already in counts as done.
            if snapshot.playing == wantPlaying { return finish(true) }
            optimistic { $0.elapsed = Self.position(of: $0); $0.at = Date(); $0.playing = wantPlaying; $0.rate = wantPlaying ? 1 : 0 }
            send(wantPlaying ? .play : .pause, finish)
        case "next": send(.next, finish)
        case "prev": send(.previous, finish)
        case "vol_up", "vol_down":
            let step = Float(VLCController.volumeSteps[action] ?? 0) / Float(VLCController.volumeMax)
            guard let level = SystemVolume.get(), SystemVolume.set(level + step) else { return completion(unsupported) }
            finish(true)
        default:
            let seconds: Double
            switch action {
            case "back60": seconds = -60
            case "back10": seconds = -10
            case "fwd10": seconds = 10
            case "fwd60": seconds = 60
            default: return completion(unsupported)
            }
            guard snapshot.duration > 0 else { return completion(unsupported) }
            let target = min(max(Self.position(of: snapshot) + seconds, 0), snapshot.duration)
            optimistic { $0.elapsed = target; $0.at = Date() }
            send(.seek, argument: target, finish)
        }
    }

    private func optimistic(_ change: (inout Snapshot) -> Void) {
        lock.lock()
        if var s = snapshot { change(&s); snapshot = s }
        lock.unlock()
    }

    private func send(_ command: Command, argument: Double = 0, _ done: @escaping (Bool) -> Void) {
        guard let helper = helperPath else { return done(false) }
        let process = Process()
        process.executableURL = URL(fileURLWithPath: "/usr/bin/perl")
        process.arguments = ["-e", Self.perlScript, helper, "mrh_command"]
        var environment = ProcessInfo.processInfo.environment
        environment["MRH_CMD"] = String(command.rawValue)
        environment["MRH_ARG"] = String(argument)
        process.environment = environment
        process.standardInput = FileHandle.nullDevice
        process.standardOutput = FileHandle.nullDevice
        process.standardError = FileHandle.nullDevice
        process.terminationHandler = { done($0.terminationStatus == 0) }
        do { try process.run() } catch { return done(false) }
        // A command never takes this long; do not leave a stuck helper behind.
        DispatchQueue.global().asyncAfter(deadline: .now() + 3) { if process.isRunning { process.terminate() } }
    }
}

/// The Mac's output volume (macOS has no per-app volume). 0...1, nil if the device has none.
enum SystemVolume {
    private static let virtualMainVolume: AudioObjectPropertySelector = 0x766D_7663 // 'vmvc'

    private static func address() -> AudioObjectPropertyAddress {
        AudioObjectPropertyAddress(mSelector: virtualMainVolume, mScope: kAudioDevicePropertyScopeOutput,
                                   mElement: kAudioObjectPropertyElementMain)
    }

    private static func device() -> AudioDeviceID? {
        var id = AudioDeviceID(0)
        var size = UInt32(MemoryLayout<AudioDeviceID>.size)
        var a = AudioObjectPropertyAddress(mSelector: kAudioHardwarePropertyDefaultOutputDevice,
                                           mScope: kAudioObjectPropertyScopeGlobal,
                                           mElement: kAudioObjectPropertyElementMain)
        guard AudioObjectGetPropertyData(AudioObjectID(kAudioObjectSystemObject), &a, 0, nil, &size, &id) == 0,
              id != kAudioObjectUnknown else { return nil }
        return id
    }

    static func get() -> Float? {
        guard let id = device() else { return nil }
        var a = address()
        guard AudioObjectHasProperty(id, &a) else { return nil }
        var value = Float32(0)
        var size = UInt32(MemoryLayout<Float32>.size)
        return AudioObjectGetPropertyData(id, &a, 0, nil, &size, &value) == 0 ? value : nil
    }

    static func set(_ level: Float) -> Bool {
        guard let id = device() else { return false }
        var a = address()
        var settable = DarwinBoolean(false)
        guard AudioObjectIsPropertySettable(id, &a, &settable) == 0, settable.boolValue else { return false }
        var value = Float32(min(max(level, 0), 1))
        return AudioObjectSetPropertyData(id, &a, 0, nil, UInt32(MemoryLayout<Float32>.size), &value) == 0
    }
}
