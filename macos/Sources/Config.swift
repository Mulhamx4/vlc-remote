import Foundation

enum Player: String, Codable {
    case vlc, system
}

/// The settings file. Same keys as the Windows app's `config.json`, so a file can be copied
/// between the two (`mica` is kept only for that; macOS has no use for it).
struct Config: Codable {
    var host = "127.0.0.1"
    var port = 8765
    var player = Player.system
    var mica: Bool?
    var window_width = 460.0
    var window_height = 700.0
    /// "auto" (the system's language), "ar" or "en".
    var language = "auto"
    /// Whether friends may skip to the next / previous item. Off unless the host turns it on.
    var allow_tracks = false
    /// Whether friends must type a name before using the controls.
    var require_name = false
    /// In "any player" mode, the app (bundle id) to stick to. nil = automatic.
    var media_app: String?
    var vlc_url = "http://127.0.0.1:8090"
    var vlc_password = ""
    var vlc_path = "/Applications/VLC.app/Contents/MacOS/VLC"
    var access_key = ""

    init() {}

    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        let d = Config()
        host = try c.decodeIfPresent(String.self, forKey: .host) ?? d.host
        port = try c.decodeIfPresent(Int.self, forKey: .port) ?? d.port
        player = try c.decodeIfPresent(Player.self, forKey: .player) ?? d.player
        mica = try c.decodeIfPresent(Bool.self, forKey: .mica)
        window_width = try c.decodeIfPresent(Double.self, forKey: .window_width) ?? d.window_width
        window_height = try c.decodeIfPresent(Double.self, forKey: .window_height) ?? d.window_height
        language = try c.decodeIfPresent(String.self, forKey: .language) ?? d.language
        allow_tracks = try c.decodeIfPresent(Bool.self, forKey: .allow_tracks) ?? d.allow_tracks
        require_name = try c.decodeIfPresent(Bool.self, forKey: .require_name) ?? d.require_name
        media_app = try c.decodeIfPresent(String.self, forKey: .media_app)
        vlc_url = try c.decodeIfPresent(String.self, forKey: .vlc_url) ?? d.vlc_url
        vlc_password = try c.decodeIfPresent(String.self, forKey: .vlc_password) ?? d.vlc_password
        vlc_path = try c.decodeIfPresent(String.self, forKey: .vlc_path) ?? d.vlc_path
        access_key = try c.decodeIfPresent(String.self, forKey: .access_key) ?? d.access_key
    }

    /// The friends page on this Mac, with the key, for trying it out.
    var localLink: String { "http://\(host):\(port)/#\(access_key)" }
}

struct AppError: Error, CustomStringConvertible {
    let description: String
    init(_ description: String) { self.description = description }
}

enum ConfigFile {
    static var url: URL {
        if let path = ProcessInfo.processInfo.environment["VLC_REMOTE_CONFIG"] {
            return URL(fileURLWithPath: path)
        }
        return FileManager.default.homeDirectoryForCurrentUser
            .appendingPathComponent("Library/Application Support/vlc-remote/config.json")
    }

    /// Reads the settings, creating the file when missing. The access key and the VLC password
    /// are generated when empty: the password only links this app to the VLC it starts.
    static func load() throws -> Config {
        let url = Self.url
        let existed = FileManager.default.fileExists(atPath: url.path)
        var config = Config()
        if existed {
            do {
                var data = try Data(contentsOf: url)
                if data.starts(with: [0xEF, 0xBB, 0xBF]) { data.removeFirst(3) }
                config = try JSONDecoder().decode(Config.self, from: data)
            } catch let error as DecodingError {
                throw AppError("\(url.path) is not valid JSON: \(error)")
            } catch {
                throw AppError("Could not read \(url.path): \(error.localizedDescription)")
            }
        }
        var changed = !existed
        if config.access_key.isEmpty { config.access_key = try randomToken(); changed = true }
        if config.vlc_password.isEmpty { config.vlc_password = try randomToken(); changed = true }
        if changed { try save(config) }
        return config
    }

    static func save(_ config: Config) throws {
        let url = Self.url
        do {
            try FileManager.default.createDirectory(
                at: url.deletingLastPathComponent(), withIntermediateDirectories: true)
            let encoder = JSONEncoder()
            encoder.outputFormatting = [.prettyPrinted, .withoutEscapingSlashes]
            try encoder.encode(config).write(to: url, options: .atomic)
            try? FileManager.default.setAttributes([.posixPermissions: 0o600], ofItemAtPath: url.path)
        } catch {
            throw AppError("Could not write \(url.path): \(error.localizedDescription)")
        }
    }

    private static func randomToken() throws -> String {
        var bytes = [UInt8](repeating: 0, count: 16)
        guard SecRandomCopyBytes(kSecRandomDefault, bytes.count, &bytes) == errSecSuccess else {
            throw AppError("Could not create a random key")
        }
        return Data(bytes).base64EncodedString()
            .replacingOccurrences(of: "+", with: "-")
            .replacingOccurrences(of: "/", with: "_")
            .replacingOccurrences(of: "=", with: "")
    }
}

/// The settings, shared between the window and the server.
final class ConfigStore {
    private let lock = NSLock()
    private var value: Config
    var onSaveError: ((String) -> Void)?

    init(_ config: Config) { value = config }

    var config: Config {
        lock.lock(); defer { lock.unlock() }
        return value
    }

    @discardableResult
    func update(_ change: (inout Config) -> Void) -> Config {
        lock.lock()
        change(&value)
        let copy = value
        lock.unlock()
        do { try ConfigFile.save(copy) } catch { onSaveError?("\(error)") }
        return copy
    }
}
