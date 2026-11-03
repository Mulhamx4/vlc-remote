import Foundation

private func describe(_ outcome: VlcLaunch) -> String {
    switch outcome {
    case .reused(let ignored):
        return "VLC is already running with its web interface; using it."
            + (ignored ? "\nOpen the video in that VLC window; files given to this command are ignored." : "")
    case .started: return "VLC is up."
    case .opened: return "The video was opened in VLC."
    case .wrongPassword:
        return "A VLC is already on that port but rejects the password in the settings file.\nClose that VLC window and run this again."
    case .notFound: return "VLC was not found. Set vlc_path in the settings file, or start VLC with its web interface yourself."
    case .failed(let detail): return "Could not start VLC (\(detail))."
    case .notAnswering: return "VLC was started but its web interface is not answering yet; check the VLC window."
    }
}

/// Console mode: no window, everything is printed to the terminal.
func runHeadless(_ options: Options) -> Never {
    let config: Config
    do { config = try ConfigFile.load() } catch {
        FileHandle.standardError.write(Data("\(error)\n".utf8))
        exit(1)
    }
    let store = ConfigStore(config)
    let remote = Remote(store: store)
    let tunnel = Tunnel()
    remote.onAction = { who, action in print("\(nowHMS())  \(who.isEmpty ? "?" : who)  \(action)") }

    let ready = DispatchSemaphore(value: 0)
    var failure: BindError?
    remote.start { failure = $0; ready.signal() }
    ready.wait()
    switch failure {
    case .inUse(let port):
        FileHandle.standardError.write(Data("Port \(port) is already in use. Is VLC Remote already running? Close it and try again.\n".utf8))
        exit(1)
    case .other(let detail):
        FileHandle.standardError.write(Data("Could not start the server: \(detail)\n".utf8))
        exit(1)
    case nil: break
    }
    print("VLC Remote is running at http://\(config.host):\(config.port)")
    print("Access key: \(config.access_key)")
    print("Local test link: \(config.localLink)")
    print("Settings file: \(ConfigFile.url.path)")

    if config.player == .system {
        print("Controlling what macOS shows as Now Playing (\"player\": \"system\").")
    } else if !options.noVLC {
        print(describe(remote.vlc.ensure(files: options.files)))
    }

    if !options.noTunnel {
        let started = tunnel.start(port: config.port, key: config.access_key, onLink: { link in
            print("\nFriends link:  \(link)\n")
            if copyToClipboard(link) { print("(The link was copied to the clipboard.)") }
        }, onEnded: { detail in
            if let detail { print("Could not open the public link: \(detail)") }
            else { print("The tunnel stopped, so the public link no longer works. Restart to get a new one.") }
        })
        if !started {
            print("cloudflared was not found, so there is no public link. Install it: \(Tunnel.installHint)")
        }
    }

    // Ctrl+C / kill: close the tunnel and the VLC we started, like closing the window does.
    var sources: [DispatchSourceSignal] = []
    for signalNumber in [SIGINT, SIGTERM] {
        signal(signalNumber, SIG_IGN)
        let source = DispatchSource.makeSignalSource(signal: signalNumber, queue: .global())
        source.setEventHandler {
            remote.setClosing()
            sleepMs(2600)
            tunnel.stop()
            remote.stop()
            remote.vlc.closeStarted()
            exit(0)
        }
        source.resume()
        sources.append(source)
    }
    withExtendedLifetime(sources) { dispatchMain() }
}
