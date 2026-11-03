import Foundation

/// The public link: a Cloudflare quick tunnel to the page server.
final class Tunnel {
    private var child: ManagedChild?
    private let lock = NSLock()

    static var installHint: String { "brew install cloudflared" }

    static var brewPath: String? {
        ["/opt/homebrew/bin/brew", "/usr/local/bin/brew"].first { FileManager.default.isExecutableFile(atPath: $0) }
    }

    /// Where the app keeps the cloudflared it downloads: next to the settings file.
    static var localPath: URL { ConfigFile.url.deletingLastPathComponent().appendingPathComponent("cloudflared") }

    /// cloudflared on PATH, the one the app downloaded, or in the Homebrew folders (apps
    /// opened from Finder do not get the shell's PATH).
    static func find() -> String? {
        var candidates = (ProcessInfo.processInfo.environment["PATH"] ?? "").split(separator: ":").map { "\($0)/cloudflared" }
        candidates += [localPath.path, "/opt/homebrew/bin/cloudflared", "/usr/local/bin/cloudflared"]
        return candidates.first { FileManager.default.isExecutableFile(atPath: $0) }
    }

    /// `onLink` gets the full friends link once the tunnel is up. `onEnded(detail)` runs when
    /// cloudflared stops: `detail` is cloudflared's last error when it stopped before giving a
    /// link, nil when a working tunnel closed. Returns false when cloudflared is missing.
    func start(port: Int, key: String, onLink: @escaping (String) -> Void, onEnded: @escaping (String?) -> Void) -> Bool {
        guard let executable = Self.find(),
              let child = ManagedChild(executable: executable,
                                       arguments: ["tunnel", "--no-autoupdate", "--url", "http://127.0.0.1:\(port)"],
                                       captureLog: true) else { return false }
        lock.lock(); self.child = child; lock.unlock()
        var announced = false
        var lastError: String?
        var buffer = Data()
        let handle = child.stderr.fileHandleForReading
        // Keep draining after the link is found so cloudflared never blocks on a full pipe.
        handle.readabilityHandler = { handle in
            let data = handle.availableData
            if data.isEmpty {
                handle.readabilityHandler = nil
                return onEnded(announced ? nil : (lastError ?? "cloudflared stopped"))
            }
            guard !announced else { return }
            buffer.append(data)
            while let newline = buffer.firstIndex(of: 0x0A) {
                let line = String(decoding: buffer[..<newline], as: UTF8.self)
                buffer.removeSubrange(...newline)
                if let base = tunnelLink(line) {
                    announced = true
                    buffer = Data()
                    return onLink("\(base)/#\(key)")
                }
                if line.contains(" ERR ") || line.contains("error=") {
                    lastError = Self.readableError(line)
                }
            }
            if buffer.count > 64 * 1024 { buffer = Data() }
        }
        return true
    }

    /// The message part of a cloudflared log line ("2026-11-03T10:00:00Z ERR failed to ... error=...").
    private static func readableError(_ line: String) -> String {
        var text = line
        if let range = text.range(of: " ERR ") { text = String(text[range.upperBound...]) }
        text = text.trimmingCharacters(in: .whitespaces)
        return String(text.prefix(160))
    }

    func stop() {
        lock.lock(); let child = self.child; self.child = nil; lock.unlock()
        child?.stderr.fileHandleForReading.readabilityHandler = nil
        child?.stop()
    }

    // MARK: Installing cloudflared

    /// Downloads cloudflared from Cloudflare's GitHub releases into the settings folder (no
    /// installer, no admin rights) and keeps it only if macOS confirms it is signed by
    /// Cloudflare. `progress(megabytes)` is called while it downloads. Blocking.
    static func install(progress: @escaping (Int) -> Void) -> Result<String, AppError> {
        // Homebrew is the usual way on a Mac and keeps cloudflared updated with everything else.
        if let brew = brewPath {
            let result = runCapturing(brew, ["install", "cloudflared"], environment: brewEnvironment)
            if let path = find() { return .success(path) }
            if !result.ok { return .failure(AppError(result.tail.isEmpty ? "brew install cloudflared failed" : result.tail)) }
        }
        #if arch(arm64)
        let arch = "arm64"
        #else
        let arch = "amd64"
        #endif
        guard let url = URL(string: "https://github.com/cloudflare/cloudflared/releases/latest/download/cloudflared-darwin-\(arch).tgz") else {
            return .failure(AppError("bad url"))
        }
        let folder = localPath.deletingLastPathComponent()
        let work = folder.appendingPathComponent("download-\(UUID().uuidString)")
        let fm = FileManager.default
        defer { try? fm.removeItem(at: work) }
        do { try fm.createDirectory(at: work, withIntermediateDirectories: true) } catch {
            return .failure(AppError("\(work.path): \(error.localizedDescription)"))
        }
        let archive = work.appendingPathComponent("cloudflared.tgz")
        let download = Downloader(progress: progress)
        if let failure = download.fetch(url, to: archive) { return .failure(AppError("download failed: \(failure)")) }
        guard run("/usr/bin/tar", ["-xzf", archive.path, "-C", work.path]) else {
            return .failure(AppError("could not unpack the download"))
        }
        let binary = work.appendingPathComponent("cloudflared")
        guard fm.fileExists(atPath: binary.path) else { return .failure(AppError("the download has no cloudflared in it")) }
        guard signedByCloudflare(binary.path) else {
            return .failure(AppError("the downloaded file is not signed by Cloudflare, so it was deleted"))
        }
        do {
            try? fm.removeItem(at: localPath)
            try fm.moveItem(at: binary, to: localPath)
            try fm.setAttributes([.posixPermissions: 0o755], ofItemAtPath: localPath.path)
        } catch { return .failure(AppError("\(localPath.path): \(error.localizedDescription)")) }
        return .success(localPath.path)
    }

    /// A valid Apple "Developer ID Application" signature whose certificate belongs to Cloudflare, Inc.
    static func signedByCloudflare(_ path: String) -> Bool {
        // An Apple-issued Developer ID certificate; whose it is is checked on the next line.
        let requirement = "anchor apple generic and certificate 1[field.1.2.840.113635.100.6.2.6] exists "
            + "and certificate leaf[field.1.2.840.113635.100.6.1.13] exists"
        // "-R" takes a file unless the requirement text starts with "=".
        guard run("/usr/bin/codesign", ["--verify", "--strict", "-R", "=" + requirement, path]) else { return false }
        let details = runCapturing("/usr/bin/codesign", ["-dv", "--verbose=2", path])
        return details.output.contains("Authority=Developer ID Application: Cloudflare")
    }
}

/// A blocking download with a megabyte counter.
private final class Downloader: NSObject, URLSessionDownloadDelegate {
    private let progress: (Int) -> Void
    private let done = DispatchSemaphore(value: 0)
    private var failure: String?
    private var destination: URL?

    init(progress: @escaping (Int) -> Void) { self.progress = progress }

    func fetch(_ url: URL, to destination: URL) -> String? {
        self.destination = destination
        let session = URLSession(configuration: .ephemeral, delegate: self, delegateQueue: nil)
        session.downloadTask(with: url).resume()
        done.wait()
        session.finishTasksAndInvalidate()
        return failure
    }

    func urlSession(_ session: URLSession, downloadTask: URLSessionDownloadTask, didWriteData _: Int64,
                    totalBytesWritten written: Int64, totalBytesExpectedToWrite _: Int64) {
        progress(Int(written / 1_000_000))
    }

    func urlSession(_ session: URLSession, downloadTask: URLSessionDownloadTask, didFinishDownloadingTo location: URL) {
        if let status = (downloadTask.response as? HTTPURLResponse)?.statusCode, status != 200 {
            failure = "HTTP \(status)"
            return
        }
        do { try FileManager.default.moveItem(at: location, to: destination!) } catch { failure = error.localizedDescription }
    }

    func urlSession(_ session: URLSession, task: URLSessionTask, didCompleteWithError error: Error?) {
        if let error { failure = error.localizedDescription }
        done.signal()
    }
}
