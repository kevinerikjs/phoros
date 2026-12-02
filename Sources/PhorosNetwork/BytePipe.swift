import Foundation

/// What a byte pipe tells the connection running on it.
public enum PhorosBytePipeEvent: Sendable {
    /// The pipe can carry bytes now.
    case ready
    /// Bytes from the other end, in order. Chunk boundaries carry no meaning.
    case bytes(Data)
    /// The pipe closed. `code` is the close code when the pipe has one (a WebSocket close
    /// code such as 4404 from the Beam Anywhere server), nil for a transport failure.
    case closed(code: Int?, reason: String?)
}

/// A reliable, ordered byte stream that is not an `NWConnection`: what `PhorosConnection`
/// needs to run the v1 protocol over something else, such as the Beam Anywhere WebSocket
/// (`PhorosWebSocketPipe`). The framing, encryption and session on top are unchanged.
///
/// A pipe delivers every event on the queue given to `start`, and accepts `write` from any
/// thread, keeping the order of the calls.
public protocol PhorosBytePipe: AnyObject {
    /// Opens the pipe. Called once.
    func start(queue: DispatchQueue, onEvent: @escaping (PhorosBytePipeEvent) -> Void)
    /// Writes bytes after everything written before. `completion` runs when the pipe has
    /// taken them, with the error if it failed.
    func write(_ data: Data, completion: @escaping (Error?) -> Void)
    /// Closes the pipe. No events after this.
    func close()
}

/// Why a pipe write failed.
public struct PhorosBytePipeError: Error, Equatable, Sendable {
    public var reason: String
    public init(_ reason: String) { self.reason = reason }
}

/// A byte pipe over a WebSocket, as the Beam Anywhere server relays it.
///
/// Bytes go out as binary messages of at most `maximumMessageSize` (64 KiB); the stream is
/// cut wherever it falls, so message boundaries mean nothing and the receiver joins them
/// back into one stream. Text messages are the server's own control channel (JSON): they
/// never enter the stream and go to `onText`. `sendText` writes one.
///
/// ```swift
/// let pipe = PhorosWebSocketPipe(url: connectURL, headers: ["Authorization": "Bearer \(pass)"],
///                                readyMessageType: "ready")
/// pipe.onText = { json in … }                      // {"type":"ready","sessionID":…,"iceServers":[…]}
/// let link = PhorosConnection(pipe: pipe, security: .client(.authenticate(deviceID: id, secret: secret)))
/// link.start()
/// ```
///
/// With `readyMessageType` set, the pipe reports `.ready` only after a text message of that
/// `type` arrives, so nothing is written before the server joins the two ends. Built on
/// `URLSessionWebSocketTask`: TLS, proxies and custom request headers come from URLSession.
public final class PhorosWebSocketPipe: NSObject, PhorosBytePipe, @unchecked Sendable {
    /// The largest binary message the pipe sends.
    public static let maximumMessageSize = 64 * 1024

    /// Text messages from the server, on the pipe's queue.
    public var onText: ((String) -> Void)?

    public let request: URLRequest
    public let readyMessageType: String?
    private let configuration: URLSessionConfiguration

    /// Set once by `start`; read from any thread.
    private let queueLock = NSLock()
    private var _queue: DispatchQueue?
    private var queue: DispatchQueue? { queueLock.withLock { _queue } }

    // Everything below is touched on `queue` only.
    private var onEvent: ((PhorosBytePipeEvent) -> Void)?
    private var session: URLSession?
    private var task: URLSessionWebSocketTask?
    private var isReady = false
    private var finished = false
    private var outbox: [(message: URLSessionWebSocketTask.Message, completion: ((Error?) -> Void)?)] = []
    private var sending = false

    /// `headers` go on the upgrade request, for example `Authorization` or `X-Beam-Host`.
    public init(url: URL, headers: [String: String] = [:], readyMessageType: String? = nil, configuration: URLSessionConfiguration = .default) {
        var request = URLRequest(url: url)
        for (name, value) in headers { request.setValue(value, forHTTPHeaderField: name) }
        self.request = request
        self.readyMessageType = readyMessageType
        self.configuration = configuration
    }

    /// Cuts `data` into the binary messages the pipe sends.
    public static func chunks(_ data: Data, maximum: Int = maximumMessageSize) -> [Data] {
        guard !data.isEmpty else { return [] }
        var out: [Data] = []
        out.reserveCapacity(data.count / maximum + 1)
        var index = data.startIndex
        while index < data.endIndex {
            let end = data.index(index, offsetBy: maximum, limitedBy: data.endIndex) ?? data.endIndex
            out.append(Data(data[index..<end]))
            index = end
        }
        return out
    }

    public func start(queue target: DispatchQueue, onEvent: @escaping (PhorosBytePipeEvent) -> Void) {
        // A serial queue of the pipe's own on top of the caller's: the state below assumes one
        // thread at a time, and callers pass global (concurrent) queues. On one, two writes
        // raced on the outbox: frames went out of order (the far end's decryption failed) or
        // a send read freed memory (BEAM-155).
        let queue = DispatchQueue(label: "phoros.websocket-pipe", qos: .userInteractive, target: target)
        let first = queueLock.withLock { () -> Bool in
            guard _queue == nil else { return false }
            _queue = queue
            return true
        }
        guard first else { return }
        queue.async { [self] in
            self.onEvent = onEvent
            let operations = OperationQueue()
            operations.underlyingQueue = queue
            operations.maxConcurrentOperationCount = 1
            // The session holds its delegate strongly; a proxy keeps that from owning the pipe.
            let session = URLSession(configuration: configuration, delegate: DelegateProxy(self), delegateQueue: operations)
            let task = session.webSocketTask(with: request)
            task.maximumMessageSize = 4 << 20
            self.session = session
            self.task = task
            task.resume()
            receive()
        }
    }

    public func write(_ data: Data, completion: @escaping (Error?) -> Void) {
        let parts = Self.chunks(data)
        guard let target = queue else { return completion(PhorosBytePipeError("not started")) }
        target.async { [self] in
            guard !finished else { return completion(PhorosBytePipeError("closed")) }
            guard !parts.isEmpty else { return completion(nil) }
            for (index, part) in parts.enumerated() {
                outbox.append((.data(part), index == parts.count - 1 ? completion : nil))
            }
            pump()
        }
    }

    /// Sends one text message (server control JSON, or `ping`).
    public func sendText(_ text: String, completion: ((Error?) -> Void)? = nil) {
        guard let target = queue else { completion?(PhorosBytePipeError("not started")); return }
        target.async { [self] in
            guard !finished else { completion?(PhorosBytePipeError("closed")); return }
            outbox.append((.string(text), completion))
            pump()
        }
    }

    public func close() {
        guard let target = queue else { return }
        target.async { [self] in
            guard !finished else { return }
            finished = true
            onEvent = nil
            failOutbox(PhorosBytePipeError("closed"))
            task?.cancel(with: .normalClosure, reason: nil)
            session?.invalidateAndCancel()
        }
    }

    // MARK: Queue only

    private func pump() {
        guard !sending, !outbox.isEmpty, let task, !finished else { return }
        sending = true
        let (message, completion) = outbox.removeFirst()
        // One message in flight at a time: the order is the stream's order, and a write
        // completes only once the socket took it, which is the backpressure the v1
        // transport measures its backlog by.
        task.send(message) { [weak self] error in
            guard let self else { return }
            self.queue?.async {
                self.sending = false
                completion?(error)
                if let error {
                    self.failOutbox(error)
                    self.finish(code: self.closeCode(), reason: error.localizedDescription)
                    return
                }
                self.pump()
            }
        }
    }

    private func failOutbox(_ error: Error) {
        let pending = outbox
        outbox = []
        for item in pending { item.completion?(error) }
    }

    private func receive() {
        task?.receive { [weak self] result in
            guard let self else { return }
            self.queue?.async {
                guard !self.finished else { return }
                switch result {
                case .success(.data(let data)):
                    self.onEvent?(.bytes(data))
                case .success(.string(let text)):
                    self.onText?(text)
                    if !self.isReady, let wanted = self.readyMessageType, Self.messageType(text) == wanted {
                        self.becomeReady()
                    }
                case .success:
                    break
                case .failure(let error):
                    self.finish(code: self.closeCode(), reason: self.task?.closeReason.flatMap { String(data: $0, encoding: .utf8) } ?? error.localizedDescription)
                    return
                }
                self.receive()
            }
        }
    }

    private func closeCode() -> Int? {
        guard let task, task.closeCode != .invalid else { return nil }
        return task.closeCode.rawValue
    }

    static func messageType(_ text: String) -> String? {
        guard let data = text.data(using: .utf8),
              let object = try? JSONSerialization.jsonObject(with: data) as? [String: Any] else { return nil }
        return object["type"] as? String
    }

    fileprivate func didOpen() {
        guard !finished else { return }
        if readyMessageType == nil { becomeReady() }
    }

    private func becomeReady() {
        guard !isReady else { return }
        isReady = true
        onEvent?(.ready)
        pump()
    }

    fileprivate func finish(code: Int?, reason: String?) {
        guard !finished else { return }
        finished = true
        failOutbox(PhorosBytePipeError(reason ?? "closed"))
        let handler = onEvent
        onEvent = nil
        handler?(.closed(code: code, reason: reason))
        session?.invalidateAndCancel()
    }

    private final class DelegateProxy: NSObject, URLSessionWebSocketDelegate {
        weak var pipe: PhorosWebSocketPipe?
        init(_ pipe: PhorosWebSocketPipe) { self.pipe = pipe }

        func urlSession(_ session: URLSession, webSocketTask: URLSessionWebSocketTask, didOpenWithProtocol protocol: String?) {
            pipe?.didOpen()
        }

        func urlSession(_ session: URLSession, webSocketTask: URLSessionWebSocketTask, didCloseWith closeCode: URLSessionWebSocketTask.CloseCode, reason: Data?) {
            pipe?.finish(code: closeCode.rawValue, reason: reason.flatMap { String(data: $0, encoding: .utf8) })
        }

        func urlSession(_ session: URLSession, task: URLSessionTask, didCompleteWithError error: Error?) {
            // A refused upgrade (401, 404, …) ends here: report the HTTP status as the code.
            let status = (task.response as? HTTPURLResponse)?.statusCode
            let code = status.flatMap { $0 == 101 ? nil : $0 }
            pipe?.finish(code: code, reason: error?.localizedDescription ?? "closed")
        }
    }
}
