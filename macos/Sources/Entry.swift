import AppKit
import SwiftUI

struct Options {
    var noVLC = false
    var noTunnel = false
    var files: [String] = []
}

let usage = """
Usage: VLCRemote [options] [video files]

Starts VLC (with its web interface), the remote page and a public Cloudflare tunnel,
and shows the link to send to your friends. Dragging a video onto the app opens it.

Options:
  --headless    run in the console instead of a window
  --no-vlc      don't start VLC (it must already have its web interface on)
  --no-tunnel   local only, no public link
  -h, --help    show this help

Settings live in ~/Library/Application Support/vlc-remote/config.json (VLC_REMOTE_CONFIG
overrides its path). Set "player" to "system" there to control whatever macOS shows as
Now Playing (YouTube in a browser, Spotify, ...) instead of VLC; the window has a switch for it.
"""

var launchOptions = Options()

@main
enum Entry {
    static func main() {
        let arguments = Array(CommandLine.arguments.dropFirst())
        let has = { (flag: String) in arguments.contains(flag) }
        if has("-h") || has("--help") {
            print(usage)
            exit(0)
        }
        launchOptions = Options(noVLC: has("--no-vlc"), noTunnel: has("--no-tunnel"),
                                files: arguments.filter { !$0.hasPrefix("-") })
        if has("--headless") { runHeadless(launchOptions) }
        // Finder hands files over through the app delegate; keep only real paths from the command line.
        launchOptions.files = launchOptions.files.filter { FileManager.default.fileExists(atPath: $0) }
        VLCRemoteApp.main()
    }
}

struct VLCRemoteApp: App {
    @NSApplicationDelegateAdaptor(AppDelegate.self) private var delegate

    var body: some Scene {
        Window("VLC Remote", id: "main") {
            ContentView(model: delegate.model)
        }
        .defaultSize(width: 480, height: 760)
        .windowResizability(.contentMinSize)
        .commands {
            CommandGroup(replacing: .newItem) {}
        }

        Settings {
            SettingsView(model: delegate.model)
        }
    }
}

final class AppDelegate: NSObject, NSApplicationDelegate {
    lazy var model: AppModel = {
        do { return try AppModel(options: launchOptions) } catch {
            let alert = NSAlert()
            alert.messageText = "VLC Remote"
            alert.informativeText = "\(error)"
            alert.alertStyle = .critical
            alert.runModal()
            exit(1)
        }
    }()

    func applicationDidFinishLaunching(_ notification: Notification) {
        model.start()
        // Closing the main window ends the app (and everything it started), like the Windows app.
        NotificationCenter.default.addObserver(forName: NSWindow.willCloseNotification, object: nil, queue: .main) { note in
            guard let window = note.object as? NSWindow, window.identifier?.rawValue.hasPrefix("main") == true else { return }
            NSApp.terminate(nil)
        }
    }

    func applicationShouldTerminate(_ sender: NSApplication) -> NSApplication.TerminateReply {
        model.quit { NSApp.reply(toApplicationShouldTerminate: true) }
        return .terminateLater
    }

    func application(_ application: NSApplication, open urls: [URL]) {
        model.openFiles(urls.filter(\.isFileURL).map(\.path))
    }
}
