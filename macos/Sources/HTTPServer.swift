import Foundation
import Network

struct HTTPRequest {
    let method: String
    let path: String
    /// Header names are lowercased.
    let headers: [String: String]
}

struct HTTPResponse {
    var status = 200
    var headers: [String: String] = [:]
    var body = Data()
}

enum BindError: Error {
    case inUse(Int)
    case other(String)
}

/// A minimal HTTP/1.1 server on Network.framework: event driven, so it costs nothing while idle.
/// One request per connection (`Connection: close`), which is all the friends page needs.
final class HTTPServer {
    private var listener: NWListener?
    private let queue = DispatchQueue(label: "vlc-remote.http", qos: .userInitiated)
    var handler: ((HTTPRequest, @escaping (HTTPResponse) -> Void) -> Void)?

    func start(host: String, port: Int, completion: @escaping (BindError?) -> Void) {
        guard let nwPort = NWEndpoint.Port(rawValue: UInt16(clamping: port)) else {
            return completion(.other("bad port \(port)"))
        }
        let parameters = NWParameters.tcp
        parameters.allowLocalEndpointReuse = true
        parameters.requiredLocalEndpoint = .hostPort(host: NWEndpoint.Host(host), port: nwPort)
        let listener: NWListener
        do { listener = try NWListener(using: parameters) } catch {
            return completion(Self.classify(error, port: port))
        }
        var reported = false
        listener.stateUpdateHandler = { state in
            switch state {
            case .ready where !reported:
                reported = true
                completion(nil)
            case .failed(let error):
                if !reported { reported = true; completion(Self.classify(error, port: port)) }
            default: break
            }
        }
        listener.newConnectionHandler = { [weak self] connection in self?.accept(connection) }
        self.listener = listener
        listener.start(queue: queue)
    }

    func stop() { listener?.cancel() }

    private static func classify(_ error: Error, port: Int) -> BindError {
        if case NWError.posix(let code) = error, code == .EADDRINUSE { return .inUse(port) }
        return .other(error.localizedDescription)
    }

    private func accept(_ connection: NWConnection) {
        connection.start(queue: queue)
        // A connection that never finishes its request is dropped.
        queue.asyncAfter(deadline: .now() + 15) { connection.cancel() }
        receive(connection, buffer: Data())
    }

    private func receive(_ connection: NWConnection, buffer: Data) {
        connection.receive(minimumIncompleteLength: 1, maximumLength: 16 * 1024) { [weak self] data, _, isComplete, error in
            guard let self else { return }
            var buffer = buffer
            if let data { buffer.append(data) }
            if let request = Self.parse(buffer) {
                self.handler?(request) { response in self.send(response, on: connection, head: request.method == "HEAD") }
            } else if error != nil || isComplete || buffer.count > 16 * 1024 {
                connection.cancel()
            } else {
                self.receive(connection, buffer: buffer)
            }
        }
    }

    /// Parses the request line and headers once the blank line has arrived. Bodies are not used.
    private static func parse(_ data: Data) -> HTTPRequest? {
        guard let end = data.range(of: Data("\r\n\r\n".utf8)) else { return nil }
        let head = String(decoding: data[..<end.lowerBound], as: UTF8.self)
        var lines = head.components(separatedBy: "\r\n")
        let parts = lines.removeFirst().split(separator: " ")
        guard parts.count >= 2 else { return HTTPRequest(method: "BAD", path: "/", headers: [:]) }
        var headers: [String: String] = [:]
        for line in lines {
            if let colon = line.firstIndex(of: ":") {
                let name = line[..<colon].lowercased()
                headers[name] = line[line.index(after: colon)...].trimmingCharacters(in: .whitespaces)
            }
        }
        return HTTPRequest(method: String(parts[0]), path: String(parts[1]), headers: headers)
    }

    private func send(_ response: HTTPResponse, on connection: NWConnection, head: Bool) {
        var text = "HTTP/1.1 \(response.status) \(Self.reason(response.status))\r\n"
        text += "Content-Length: \(response.body.count)\r\nConnection: close\r\n"
        for (name, value) in response.headers { text += "\(name): \(value)\r\n" }
        text += "\r\n"
        var out = Data(text.utf8)
        if !head { out.append(response.body) }
        connection.send(content: out, contentContext: .finalMessage, isComplete: true,
                        completion: .contentProcessed { _ in connection.cancel() })
    }

    private static func reason(_ status: Int) -> String {
        switch status {
        case 200: return "OK"
        case 400: return "Bad Request"
        case 401: return "Unauthorized"
        case 403: return "Forbidden"
        case 404: return "Not Found"
        case 503: return "Service Unavailable"
        default: return "OK"
        }
    }
}
