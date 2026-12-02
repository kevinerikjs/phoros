import Network
import XCTest
@testable import PhorosNetwork
import Phoros
import PhorosSession

private let deviceID = "phone-1"
private let secret = SharedSecret(bytes: Data(repeating: 0x42, count: 32))!

/// One end of an in-memory pipe pair. Each write reaches the other end cut into random
/// pieces, so the receiver sees boundaries that mean nothing, as over the Anywhere relay.
final class FakePipe: PhorosBytePipe, @unchecked Sendable {
    weak var peer: FakePipe?
    private let lock = NSLock()
    private var queue: DispatchQueue?
    private var onEvent: ((PhorosBytePipeEvent) -> Void)?
    private var early: [PhorosBytePipeEvent] = []
    private var rng: UInt64
    let maximumPiece: Int
    private(set) var written = 0

    init(seed: UInt64, maximumPiece: Int) { rng = seed; self.maximumPiece = maximumPiece }

    static func pair(maximumPiece: Int = 700) -> (FakePipe, FakePipe) {
        let a = FakePipe(seed: 1, maximumPiece: maximumPiece), b = FakePipe(seed: 2, maximumPiece: maximumPiece)
        a.peer = b; b.peer = a
        return (a, b)
    }

    func start(queue: DispatchQueue, onEvent: @escaping (PhorosBytePipeEvent) -> Void) {
        let pending: [PhorosBytePipeEvent] = lock.withLock {
            self.queue = queue; self.onEvent = onEvent
            defer { early = [] }
            return [.ready] + early
        }
        queue.async { pending.forEach(onEvent) }
    }

    func write(_ data: Data, completion: @escaping (Error?) -> Void) {
        var pieces: [Data] = []
        var index = data.startIndex
        lock.withLock {
            written += data.count
            while index < data.endIndex {
                rng = rng &* 6364136223846793005 &+ 1442695040888963407
                let size = Int((rng >> 33) % UInt64(maximumPiece)) + 1
                let end = data.index(index, offsetBy: size, limitedBy: data.endIndex) ?? data.endIndex
                pieces.append(Data(data[index..<end]))
                index = end
            }
        }
        peer?.deliver(pieces.map { .bytes($0) })
        completion(nil)
    }

    /// Like a real pipe: no events to this end after close, a normal close to the other.
    func close() {
        let first: Bool = lock.withLock {
            defer { closed = true; onEvent = nil; early = [] }
            return !closed
        }
        if first { peer?.deliver([.closed(code: 1000, reason: "bye")]) }
    }
    private var closed = false

    /// Closes the other end with a code, as the server would.
    func serverClose(code: Int, reason: String) { deliver([.closed(code: code, reason: reason)]) }

    private func deliver(_ events: [PhorosBytePipeEvent]) {
        let target: (DispatchQueue, (PhorosBytePipeEvent) -> Void)? = lock.withLock {
            if closed { return nil }
            guard let queue, let onEvent else { early += events; return nil }
            return (queue, onEvent)
        }
        guard let target else { return }
        target.0.async { events.forEach(target.1) }
    }
}

final class BytePipeTests: XCTestCase {
    /// Keeps both connections alive for the test: their callbacks hold them weakly.
    private var keep: [AnyObject] = []

    override func tearDown() { keep = [] }

    /// Two connections over a fake pipe pair; returns them started.
    private func link(
        host hostSecurity: PhorosConnectionSecurity = .none,
        client clientSecurity: PhorosConnectionSecurity = .none,
        maximumPiece: Int = 700,
        hostFrames: @escaping (Frame) -> Void,
        clientFrames: @escaping (Frame) -> Void = { _ in },
        clientEnd: ((PhorosConnectionEnd) -> Void)? = nil
    ) -> (host: PhorosConnection, client: PhorosConnection, pipes: (FakePipe, FakePipe)) {
        let (a, b) = FakePipe.pair(maximumPiece: maximumPiece)
        let host = PhorosConnection(pipe: a, security: hostSecurity)
        let client = PhorosConnection(pipe: b, security: clientSecurity)
        host.onFrame = hostFrames
        client.onFrame = clientFrames
        client.onEnd = { clientEnd?($0) }
        keep += [host, client]
        host.start(); client.start()
        return (host, client, (a, b))
    }

    func testFramesSurviveArbitraryChunking() {
        let count = 300
        let got = expectation(description: "all frames"); got.expectedFulfillmentCount = count
        var seen: [Data] = []
        let payloads: [Data] = (0..<count).map { i in
            let size = [0, 1, 3, 17, 1400, 70_000, 300_000][i % 7]
            return Packet.encode(.video, payload: Data((0..<size).map { UInt8(truncatingIfNeeded: $0 &+ i) }))
        }
        let (_, client, pipes) = link(hostFrames: { frame in
            if case .packet(let p) = frame { seen.append(Packet.encode(p.type, payload: p.payload)); got.fulfill() }
        })
        for p in payloads { client.send(p) }
        wait(for: [got], timeout: 10)
        XCTAssertEqual(seen, payloads, "every frame, whole and in order")
        XCTAssertEqual(pipes.1.written, payloads.reduce(0) { $0 + $1.count + 4 }, "TCP framing unchanged on the pipe")
        XCTAssertNil(client.connection.currentPath, "the NWConnection is an unstarted placeholder")
        XCTAssertTrue(client.pipe === pipes.1)
    }

    func testEncryptedSessionOverPipe() {
        let ready = expectation(description: "client ready")
        let hostGot = expectation(description: "host got")
        let clientGot = expectation(description: "client got")
        var hostLink: PhorosConnection?
        let (host, client, _) = link(
            host: .host(storedSecret: { $0 == deviceID ? secret : nil }, allowsPlaintext: false),
            client: .client(.authenticate(deviceID: deviceID, secret: secret)),
            maximumPiece: 5,
            hostFrames: { frame in
                if case .message(let json) = frame, json == Data(#"{"type":"auth_request"}"#.utf8) {
                    hostGot.fulfill()
                    hostLink?.send(Packet.encode(.control, payload: Data(#"{"type":"auth_success"}"#.utf8)))
                }
            },
            clientFrames: { frame in
                if case .packet(let p) = frame, p.payload == Data(#"{"type":"auth_success"}"#.utf8) { clientGot.fulfill() }
            }
        )
        hostLink = host
        client.onReady = { ready.fulfill() }
        wait(for: [ready], timeout: 5)
        client.send(Data(#"{"type":"auth_request"}"#.utf8))
        wait(for: [hostGot, clientGot], timeout: 5)
        XCTAssertTrue(client.isEncrypted)
        XCTAssertEqual(host.secureDeviceID, deviceID)
    }

    func testServerCloseCodeReachesOnEnd() {
        let ended = expectation(description: "ended")
        var reason: PhorosConnectionEnd?
        let (_, _, pipes) = link(hostFrames: { _ in }, clientEnd: { reason = $0; ended.fulfill() })
        pipes.1.serverClose(code: 4404, reason: "host offline")
        wait(for: [ended], timeout: 2)
        guard case .pipeClosed(let code, let text) = reason else { return XCTFail("\(String(describing: reason))") }
        XCTAssertEqual(code, 4404)
        XCTAssertEqual(text, "host offline")
    }

    func testPeerCloseIsClosedByPeerAndCancelIsCancelled() {
        let clientEnded = expectation(description: "client ended")
        let hostEnded = expectation(description: "host ended")
        var clientReason: PhorosConnectionEnd?, hostReason: PhorosConnectionEnd?
        let (host, _, _) = link(hostFrames: { _ in }, clientEnd: { clientReason = $0; clientEnded.fulfill() })
        host.onEnd = { hostReason = $0; hostEnded.fulfill() }
        host.cancel()
        wait(for: [clientEnded, hostEnded], timeout: 2)
        guard case .closedByPeer = clientReason else { return XCTFail("\(String(describing: clientReason))") }
        guard case .cancelled = hostReason else { return XCTFail("\(String(describing: hostReason))") }
    }

    func testOversizedFrameEndsTheConnection() {
        let ended = expectation(description: "ended")
        var reason: PhorosConnectionEnd?
        let (a, b) = FakePipe.pair()
        let host = PhorosConnection(pipe: a, maximumFrameLength: 1000)
        keep += [host, b]
        host.onEnd = { reason = $0; ended.fulfill() }
        host.start()
        b.start(queue: .global()) { _ in }
        b.write(Data([0, 0, 0x10, 0])) { _ in }
        wait(for: [ended], timeout: 2)
        guard case .protocolViolation(.frameTooLarge(let announced, _)) = reason else { return XCTFail("\(String(describing: reason))") }
        XCTAssertEqual(announced, 4096)
    }

    func testWebSocketChunksAreAtMost64KiB() {
        let data = Data((0..<200_000).map { UInt8(truncatingIfNeeded: $0) })
        let chunks = PhorosWebSocketPipe.chunks(data)
        XCTAssertEqual(chunks.map(\.count), [65_536, 65_536, 65_536, 3_392])
        XCTAssertEqual(chunks.reduce(Data(), +), data)
        XCTAssertEqual(PhorosWebSocketPipe.chunks(Data()).count, 0)
        XCTAssertEqual(PhorosWebSocketPipe.chunks(data[10..<20]).first, data[10..<20])
        XCTAssertEqual(PhorosWebSocketPipe.messageType(#"{"type":"ready","sessionID":"s"}"#), "ready")
        XCTAssertNil(PhorosWebSocketPipe.messageType("ping"))
    }
}

/// `PhorosWebSocketPipe` against a WebSocket server on loopback (Network.framework): request
/// headers arrive, a text message is control (and opens the pipe when it is the ready
/// message), binary messages stay at or under 64 KiB, and the byte stream echoes back whole.
final class WebSocketPipeLiveTests: XCTestCase {
    private var listener: NWListener?
    private var serverConnections: [NWConnection] = []

    override func tearDown() {
        listener?.cancel()
        serverConnections.forEach { $0.cancel() }
    }

    /// An echo server: checks the headers, sends `{"type":"ready"}` as text, then echoes every
    /// binary message and records the largest.
    private func startServer(headers seen: @escaping ([String: String]) -> Void, largest: @escaping (Int) -> Void, closeWith: NWProtocolWebSocket.CloseCode? = nil) throws -> UInt16 {
        let ws = NWProtocolWebSocket.Options()
        ws.autoReplyPing = true
        ws.maximumMessageSize = 8 << 20
        ws.setClientRequestHandler(DispatchQueue(label: "test.ws.request")) { _, requestHeaders in
            var headers: [String: String] = [:]
            for (name, value) in requestHeaders { headers[name.lowercased()] = value }
            seen(headers)
            return NWProtocolWebSocket.Response(status: .accept, subprotocol: nil)
        }
        let parameters = NWParameters.tcp
        parameters.defaultProtocolStack.applicationProtocols.insert(ws, at: 0)
        let listener = try NWListener(using: parameters, on: .any)
        let queue = DispatchQueue(label: "test.ws.server")
        listener.newConnectionHandler = { [weak self] connection in
            self?.serverConnections.append(connection)
            connection.stateUpdateHandler = { state in
                guard case .ready = state else { return }
                let text = NWProtocolWebSocket.Metadata(opcode: .text)
                connection.send(content: Data(#"{"type":"ready","sessionID":"s1"}"#.utf8), contentContext: NWConnection.ContentContext(identifier: "t", metadata: [text]), isComplete: true, completion: .contentProcessed { _ in })
                if let code = closeWith {
                    let close = NWProtocolWebSocket.Metadata(opcode: .close)
                    close.closeCode = code
                    connection.send(content: Data("host offline".utf8), contentContext: NWConnection.ContentContext(identifier: "c", metadata: [close]), isComplete: true, completion: .contentProcessed { _ in })
                    return
                }
                func receive() {
                    connection.receiveMessage { data, context, _, error in
                        guard error == nil else { return }
                        if let data, let meta = context?.protocolMetadata(definition: NWProtocolWebSocket.definition) as? NWProtocolWebSocket.Metadata, meta.opcode == .binary {
                            largest(data.count)
                            let binary = NWProtocolWebSocket.Metadata(opcode: .binary)
                            connection.send(content: data, contentContext: NWConnection.ContentContext(identifier: "b", metadata: [binary]), isComplete: true, completion: .contentProcessed { _ in })
                        }
                        receive()
                    }
                }
                receive()
            }
            connection.start(queue: queue)
        }
        let ready = expectation(description: "listening")
        listener.stateUpdateHandler = { if case .ready = $0 { ready.fulfill() } }
        listener.start(queue: queue)
        wait(for: [ready], timeout: 5)
        self.listener = listener
        return listener.port!.rawValue
    }

    func testEchoThroughWebSocketPipe() throws {
        var headers: [String: String] = [:]
        var biggest = 0
        let lock = NSLock()
        let port = try startServer(headers: { h in lock.withLock { headers = h } }, largest: { n in lock.withLock { biggest = max(biggest, n) } })
        let pipe = PhorosWebSocketPipe(url: URL(string: "ws://127.0.0.1:\(port)/v1/session?id=s1")!,
                                       headers: ["Authorization": "Bearer pass-token", "X-Beam-Host": "abc:def"],
                                       readyMessageType: "ready")
        var texts: [String] = []
        pipe.onText = { texts.append($0) }
        let link = PhorosConnection(pipe: pipe)
        let ready = expectation(description: "ready after the server's ready message")
        link.onReady = { ready.fulfill() }
        let frames: [Data] = [Data(#"{"type":"hello"}"#.utf8), Packet.encode(.video, payload: Data(repeating: 7, count: 300_000)), Data(#"{"type":"ping"}"#.utf8)]
        let echoed = expectation(description: "echoed"); echoed.expectedFulfillmentCount = frames.count
        var back: [Data] = []
        link.onFrame = { frame in
            switch frame {
            case .message(let json): back.append(json)
            case .packet(let p): back.append(Packet.encode(p.type, payload: p.payload))
            }
            echoed.fulfill()
        }
        link.start()
        wait(for: [ready], timeout: 5)
        XCTAssertEqual(texts, [#"{"type":"ready","sessionID":"s1"}"#], "text messages are control, not stream")
        for f in frames { link.send(f) }
        wait(for: [echoed], timeout: 10)
        XCTAssertEqual(back, frames)
        lock.withLock {
            XCTAssertEqual(headers["authorization"], "Bearer pass-token")
            XCTAssertEqual(headers["x-beam-host"], "abc:def")
            XCTAssertLessThanOrEqual(biggest, 64 * 1024, "binary messages are at most 64 KiB")
            XCTAssertEqual(biggest, 64 * 1024)
        }
        let ended = expectation(description: "ended")
        link.onEnd = { if case .cancelled = $0 { ended.fulfill() } }
        link.cancel()
        wait(for: [ended], timeout: 2)
    }

    /// Callers hand the pipe a global (concurrent) queue. Sends from many threads at once must
    /// still leave whole and in each sender's order (BEAM-155: they raced, which corrupted the
    /// stream or crashed in the send).
    func testConcurrentSendsOnAGlobalQueueStayWhole() throws {
        let port = try startServer(headers: { _ in }, largest: { _ in })
        let pipe = PhorosWebSocketPipe(url: URL(string: "ws://127.0.0.1:\(port)/v1/session?id=s1")!, readyMessageType: "ready")
        let link = PhorosConnection(pipe: pipe, queue: .global(qos: .userInteractive))
        let ready = expectation(description: "ready")
        link.onReady = { ready.fulfill() }
        let senders = 8, each = 150
        let echoed = expectation(description: "echoed"); echoed.expectedFulfillmentCount = senders * each
        let lock = NSLock()
        var seen: [Int: [Int]] = [:]
        var broken = 0
        link.onFrame = { frame in
            guard case .message(let json) = frame,
                  let o = try? JSONSerialization.jsonObject(with: json) as? [String: Any],
                  let sender = o["s"] as? Int, let n = o["n"] as? Int else {
                lock.withLock { broken += 1 }
                echoed.fulfill()
                return
            }
            lock.withLock { seen[sender, default: []].append(n) }
            echoed.fulfill()
        }
        link.start()
        wait(for: [ready], timeout: 5)
        DispatchQueue.concurrentPerform(iterations: senders) { sender in
            for n in 0..<each {
                let pad = String(repeating: "x", count: (n * 37) % 900)
                link.send(Data(#"{"s":\#(sender),"n":\#(n),"p":"\#(pad)"}"#.utf8))
            }
        }
        wait(for: [echoed], timeout: 20)
        lock.withLock {
            XCTAssertEqual(broken, 0)
            for sender in 0..<senders { XCTAssertEqual(seen[sender], Array(0..<each), "sender \(sender) in order") }
        }
        link.cancel()
    }

    func testServerCloseCodeArrives() throws {
        let port = try startServer(headers: { _ in }, largest: { _ in }, closeWith: .privateCode(4404))
        let pipe = PhorosWebSocketPipe(url: URL(string: "ws://127.0.0.1:\(port)/v1/connect?host=x")!, readyMessageType: "ready")
        let link = PhorosConnection(pipe: pipe)
        let ended = expectation(description: "ended")
        var reason: PhorosConnectionEnd?
        link.onEnd = { reason = $0; ended.fulfill() }
        link.start()
        wait(for: [ended], timeout: 5)
        guard case .pipeClosed(let code, _) = reason else { return XCTFail("\(String(describing: reason))") }
        XCTAssertEqual(code, 4404)
    }
}
