import Foundation
import Network
import PhorosCoreFFI

public enum PeerEvent: Equatable {
    case connected
    case channelOpen(Int)
    case iceState(Int)
    case disconnected
    /// The host's bandwidth estimate from TWCC feedback, bits per second.
    case bandwidth(Int)
    /// The peer asked for a keyframe (RTCP PLI). Host only.
    case keyframeRequested
    /// Candidate gathering finished, with this many local candidates. Only with ICE
    /// servers set (`setICEServers`). Since 1.8.0.
    case gathered(candidates: Int)
}

/// The path ICE picked and what went through TURN (Beam Anywhere, 1.8.0).
public struct RealtimeICEStats: Equatable, Sendable {
    /// The selected pair's local candidate type: `host`, `srflx`, `prflx` or `relay`, nil
    /// before a pair carries media.
    public var pathType: String?
    /// The selected pair's remote candidate type. `relay` here means the other side's TURN
    /// server carries the stream even though this side sends directly.
    public var remotePathType: String?
    /// Wire bytes this peer sent through its own TURN allocation so far.
    public var relayedBytesSent: UInt64
    /// Bytes this peer sent straight to the other side's relay candidate so far.
    public var remoteRelayBytesSent: UInt64
    /// Bytes this peer sent on the selected pair while either end of it is a relay
    /// candidate: what a TURN server carried (and Cloudflare bills) in this peer's
    /// direction. The number to report as Beam Anywhere usage.
    public var relayedBytes: UInt64

    public init(pathType: String? = nil, remotePathType: String? = nil, relayedBytesSent: UInt64 = 0, remoteRelayBytesSent: UInt64 = 0, relayedBytes: UInt64 = 0) {
        self.pathType = pathType
        self.remotePathType = remotePathType
        self.relayedBytesSent = relayedBytesSent
        self.remoteRelayBytesSent = remoteRelayBytesSent
        self.relayedBytes = relayedBytes
    }

    /// True when either side's TURN server carries the stream.
    public var isRelayed: Bool { pathType == "relay" || remotePathType == "relay" }

    static func typeName(_ code: UInt32) -> String? {
        switch code {
        case 1: return "host"
        case 2: return "srflx"
        case 3: return "prflx"
        case 4: return "relay"
        default: return nil
        }
    }
}

/// A video frame received over RTP.
public struct PeerVideoFrame {
    public var presentationTimestamp: Int64
    public var isKeyframe: Bool
    /// False when packets before this frame were lost; the decoder may show artefacts
    /// until the next keyframe.
    public var contiguous: Bool
    public var annexB: Data
}

/// One str0m peer: ICE (lite on the host), DTLS, SCTP and two data channels, reliable and
/// realtime. Either the caller owns the UDP socket and drives `feed`/`poll` (design A, here
/// with Network.framework), or the core binds its own and runs its own thread (design B).
public final class RealtimePeer {
    /// Every call takes this lock: destroy from one thread while another polls is a
    /// use-after-free otherwise. The core has its own lock inside; this one guards the handle.
    private let lock = NSLock()
    private var handle: OpaquePointer?
    private let box: Box
    private final class Box {
        var onEvent: ((PeerEvent) -> Void)?
        var onData: ((Int, UnsafeRawBufferPointer) -> Void)?
        var onVideo: ((PeerVideoFrame) -> Void)?
    }
    public var onEvent: ((PeerEvent) -> Void)? { get { box.onEvent } set { box.onEvent = newValue } }
    /// Called with each message; the bytes are valid for the call only.
    public var onData: ((Int, UnsafeRawBufferPointer) -> Void)? { get { box.onData } set { box.onData = newValue } }
    /// Called with each whole video frame received over RTP.
    public var onVideo: ((PeerVideoFrame) -> Void)? { get { box.onVideo } set { box.onVideo = newValue } }

    public let localAddress: String
    public let isHost: Bool

    public init?(isHost: Bool, localAddress: String) {
        box = Box()
        self.localAddress = localAddress
        self.isHost = isHost
        let user = Unmanaged.passUnretained(box).toOpaque()
        handle = phoros_peer_create(user, { user, kind, value in
            guard let user else { return }
            let box = Unmanaged<Box>.fromOpaque(user).takeUnretainedValue()
            switch kind {
            case UInt32(PHOROS_PEER_EVENT_CONNECTED): box.onEvent?(.connected)
            case UInt32(PHOROS_PEER_EVENT_CHANNEL_OPEN): box.onEvent?(.channelOpen(Int(value)))
            case UInt32(PHOROS_PEER_EVENT_ICE_STATE): box.onEvent?(.iceState(Int(value)))
            case UInt32(PHOROS_PEER_EVENT_DISCONNECTED): box.onEvent?(.disconnected)
            case UInt32(PHOROS_PEER_EVENT_BANDWIDTH): box.onEvent?(.bandwidth(Int(value)))
            case UInt32(PHOROS_PEER_EVENT_KEYFRAME_REQUEST): box.onEvent?(.keyframeRequested)
            case UInt32(PHOROS_PEER_EVENT_GATHERED): box.onEvent?(.gathered(candidates: Int(value)))
            default: break
            }
        }, { user, channel, bytes, len in
            guard let user else { return }
            let box = Unmanaged<Box>.fromOpaque(user).takeUnretainedValue()
            let buffer = UnsafeRawBufferPointer(start: bytes, count: len)
            if channel == UInt32(PHOROS_CHANNEL_VIDEO) {
                guard len >= 10 else { return }
                let frame = PeerVideoFrame(
                    presentationTimestamp: buffer.load(as: Int64.self),
                    isKeyframe: buffer[8] != 0,
                    contiguous: buffer[9] != 0,
                    annexB: Data(buffer[10...])
                )
                box.onVideo?(frame)
            } else {
                box.onData?(Int(channel), buffer)
            }
        }, isHost, localAddress)
        if handle == nil { return nil }
    }

    deinit { destroy() }

    public func destroy() {
        lock.lock(); defer { lock.unlock() }
        guard let handle else { return }
        self.handle = nil
        phoros_peer_destroy(handle)
    }

    /// "ufrag\npass\nfingerprint", what the bootstrap carries to the other side.
    public var localInfo: String {
        lock.lock(); defer { lock.unlock() }
        guard let handle else { return "" }
        var buffer = [CChar](repeating: 0, count: 512)
        let n = phoros_peer_local_info(handle, &buffer, buffer.count)
        return n > 0 ? String(cString: buffer) : ""
    }

    @discardableResult
    public func setRemote(info: String, address: String, nowMicros: Int64) -> Int32 {
        lock.lock(); defer { lock.unlock() }
        guard let handle else { return Int32(PHOROS_ERR_DESTROYED) }
        return phoros_peer_set_remote(handle, info, address, nowMicros)
    }

    public func feed(_ bytes: UnsafeRawBufferPointer, from source: String?, nowMicros: Int64) -> Int32 {
        lock.lock(); defer { lock.unlock() }
        guard let handle else { return Int32(PHOROS_ERR_DESTROYED) }
        return phoros_peer_feed(handle, bytes.baseAddress?.assumingMemoryBound(to: UInt8.self), bytes.count, source, nowMicros)
    }

    public func poll(nowMicros: Int64) -> CorePoll {
        lock.lock(); defer { lock.unlock() }
        guard let handle else { return .idle }
        var out = PhorosPoll(kind: PhorosPollIdle, buffer: nil, len: 0, at_us: 0)
        guard phoros_peer_poll(handle, nowMicros, &out) == Int32(PHOROS_OK) else { return .idle }
        switch out.kind {
        case PhorosPollTransmit: return .transmit(UnsafeRawBufferPointer(start: out.buffer, count: out.len))
        case PhorosPollTimeout: return .timeout(atMicros: out.at_us)
        default: return .idle
        }
    }

    @discardableResult
    public func send(channel: Int, _ bytes: UnsafeRawBufferPointer) -> Int32 {
        lock.lock(); defer { lock.unlock() }
        guard let handle else { return Int32(PHOROS_ERR_DESTROYED) }
        return phoros_peer_send(handle, UInt32(channel), bytes.baseAddress?.assumingMemoryBound(to: UInt8.self), bytes.count)
    }

    @discardableResult
    public func send(channel: Int, _ data: Data) -> Int32 {
        data.withUnsafeBytes { send(channel: channel, $0) }
    }

    /// One encoded frame over RTP. Host only. `busy` when the writer refused it.
    @discardableResult
    public func sendVideo(_ annexB: Data, presentationTimestamp: Int64, codec: Int, isKeyframe: Bool) -> Int32 {
        lock.lock(); defer { lock.unlock() }
        guard let handle else { return Int32(PHOROS_ERR_DESTROYED) }
        return annexB.withUnsafeBytes { phoros_peer_send_video(handle, $0.baseAddress?.assumingMemoryBound(to: UInt8.self), $0.count, presentationTimestamp, UInt32(codec), isKeyframe) }
    }

    /// The bitrate the host's bandwidth estimator should aim for. Host only.
    @discardableResult
    public func setDesiredBitrate(_ bitsPerSecond: Int) -> Int32 {
        lock.lock(); defer { lock.unlock() }
        guard let handle else { return Int32(PHOROS_ERR_DESTROYED) }
        return phoros_peer_set_desired_bitrate(handle, UInt64(max(0, bitsPerSecond)))
    }

    /// The socket's service class, set before `runOwnSocket`: 0 best effort, 3 video
    /// (default), 4 voice. On Wi-Fi this is the WMM access category.
    @discardableResult
    public func setServiceClass(_ serviceClass: Int32) -> Int32 {
        lock.lock(); defer { lock.unlock() }
        guard let handle else { return Int32(PHOROS_ERR_DESTROYED) }
        return phoros_peer_set_service_class(handle, serviceClass)
    }

    /// Harness stats: the last send -> wire delay and the worst since the previous read, in
    /// microseconds.
    public func wireDelay() -> (last: Int64, max: Int64) {
        lock.lock(); defer { lock.unlock() }
        guard let handle else { return (0, 0) }
        var out: [Int64] = [0, 0, 0]
        _ = phoros_peer_stats(handle, &out)
        return (out[0], out[1])
    }

    /// Harness stats: microseconds since the last datagram was read off the socket.
    public func sinceLastReceive() -> Int64 {
        lock.lock(); defer { lock.unlock() }
        guard let handle else { return -1 }
        var out: [Int64] = [0, 0, 0]
        _ = phoros_peer_stats(handle, &out)
        return out[2]
    }

    /// Design B: the core binds `localAddress` and runs its own thread.
    @discardableResult
    public func runOwnSocket() -> Int32 {
        lock.lock(); defer { lock.unlock() }
        guard let handle else { return Int32(PHOROS_ERR_DESTROYED) }
        return phoros_peer_run_own_socket(handle)
    }

    // MARK: ICE servers (Beam Anywhere, 1.8.0)

    /// Sets STUN and TURN servers for `runOwnSocket`, as the WebRTC JSON the Anywhere server
    /// returns: `[{"urls": [...], "username": ..., "credential": ...}]` (a top-level
    /// `{"iceServers": [...]}` also works). Call before `runOwnSocket`. Only `stun:` and UDP
    /// `turn:` URLs are used. Without this call, or with nothing usable in the list, the peer
    /// behaves exactly as before: one host candidate. `PHOROS_ERR_INVALID` for JSON that does
    /// not parse or a call after `runOwnSocket`.
    @discardableResult
    public func setICEServers(json: String) -> Int32 {
        lock.lock(); defer { lock.unlock() }
        guard let handle else { return Int32(PHOROS_ERR_DESTROYED) }
        return phoros_peer_set_ice_servers(handle, json)
    }

    /// Same, from already-decoded JSON (`JSONSerialization` objects).
    @discardableResult
    public func setICEServers(_ servers: Any) -> Int32 {
        guard JSONSerialization.isValidJSONObject(servers),
              let data = try? JSONSerialization.data(withJSONObject: servers),
              let json = String(data: data, encoding: .utf8) else { return Int32(PHOROS_ERR_INVALID) }
        return setICEServers(json: json)
    }

    /// Blocks until candidate gathering has finished, at most `timeout` seconds. Gathering
    /// itself gives up 1.5 s after `runOwnSocket`, so the default always returns `true`
    /// once the socket runs. Without ICE servers it returns at once. Do not call it on the
    /// main thread; `PeerEvent.gathered` is the non-blocking signal.
    @discardableResult
    public func waitForCandidates(timeout: TimeInterval = 2) -> Bool {
        lock.lock()
        guard let handle else { lock.unlock(); return false }
        lock.unlock()
        // The core's own condition variable; the handle lock is not held while waiting, so
        // `destroy` from another thread is not blocked for the wait. A destroy during the
        // wait is the caller's bug, as with every other call.
        return phoros_peer_wait_gathered(handle, UInt32(max(0, min(timeout, 60)) * 1000)) == Int32(PHOROS_OK)
    }

    /// The local candidates, each `"<typ> <ip:port>"` (`host`, `srflx`, `relay`), for
    /// `TransportOffer.candidates`. Read after gathering. Without ICE servers: the host
    /// candidate only.
    public var localCandidates: [String] {
        lock.lock(); defer { lock.unlock() }
        guard let handle else { return [] }
        var buffer = [CChar](repeating: 0, count: 4096)
        let n = phoros_peer_local_candidates(handle, &buffer, buffer.count)
        guard n > 0 else { return [] }
        return String(cString: buffer).split(separator: "\n").map(String.init)
    }

    /// Adds the other side's `TransportOffer.candidates`. Call after `setRemote`. Unknown
    /// candidate types are skipped. Returns how many were new (0 on a destroyed peer).
    @discardableResult
    public func addRemoteCandidates(_ candidates: [String], nowMicros: Int64 = 0) -> Int {
        lock.lock(); defer { lock.unlock() }
        guard let handle, !candidates.isEmpty else { return 0 }
        var added: UInt32 = 0
        guard phoros_peer_add_remote_candidates(handle, candidates.joined(separator: "\n"), nowMicros, &added) == Int32(PHOROS_OK) else { return 0 }
        return Int(added)
    }

    /// The selected path and the bytes that went through TURN.
    public var iceStats: RealtimeICEStats {
        lock.lock(); defer { lock.unlock() }
        guard let handle else { return RealtimeICEStats() }
        var out = PhorosIceStats(local_type: 0, remote_type: 0, relayed_bytes_sent: 0, remote_relay_bytes_sent: 0, relayed_bytes: 0)
        guard phoros_peer_ice_stats(handle, &out) == Int32(PHOROS_OK) else { return RealtimeICEStats() }
        return RealtimeICEStats(
            pathType: RealtimeICEStats.typeName(out.local_type),
            remotePathType: RealtimeICEStats.typeName(out.remote_type),
            relayedBytesSent: out.relayed_bytes_sent,
            remoteRelayBytesSent: out.remote_relay_bytes_sent,
            relayedBytes: out.relayed_bytes
        )
    }

    /// The selected pair's local candidate type (`host`, `srflx`, `prflx`, `relay`), nil
    /// before a pair carries media.
    public var pathType: String? { iceStats.pathType }

    /// Wire bytes sent through this peer's own TURN allocation so far.
    public var relayedBytesSent: UInt64 { iceStats.relayedBytesSent }

    /// Bytes sent on the selected pair while either end is a relay (`RealtimeICEStats.relayedBytes`).
    public var relayedBytes: UInt64 { iceStats.relayedBytes }
}

/// Design A: Network.framework owns the UDP socket and feeds the peer. One connected
/// `NWConnection` to the remote address; the peer's transmits go out on it, its receives go
/// in. Everything on one queue, the way a transport would do it.
public final class NetworkDrivenPeer {
    public let peer: RealtimePeer
    private let connection: NWConnection
    private let queue: DispatchQueue
    private var timer: DispatchSourceTimer?
    private let remote: String
    private let start = DispatchTime.now().uptimeNanoseconds

    private var nowMicros: Int64 { Int64((DispatchTime.now().uptimeNanoseconds - start) / 1000) }

    public init(peer: RealtimePeer, remoteHost: String, remotePort: UInt16, localPort: UInt16, serviceClass: NWParameters.ServiceClass? = nil, queue: DispatchQueue) {
        self.peer = peer
        self.queue = queue
        self.remote = "\(remoteHost):\(remotePort)"
        let parameters = NWParameters.udp
        parameters.requiredLocalEndpoint = .hostPort(host: "127.0.0.1", port: NWEndpoint.Port(rawValue: localPort)!)
        parameters.allowLocalEndpointReuse = true
        if let serviceClass { parameters.serviceClass = serviceClass }
        connection = NWConnection(host: NWEndpoint.Host(remoteHost), port: NWEndpoint.Port(rawValue: remotePort)!, using: parameters)
    }

    public func start(remoteInfo: String) {
        connection.stateUpdateHandler = { [weak self] state in
            guard let self, case .ready = state else { return }
            self.peer.setRemote(info: remoteInfo, address: self.remote, nowMicros: self.nowMicros)
            self.receive()
            self.pump()
        }
        connection.start(queue: queue)
        let t = DispatchSource.makeTimerSource(queue: queue)
        t.schedule(deadline: .now() + .milliseconds(5), leeway: .microseconds(200))
        t.setEventHandler { [weak self] in self?.pump() }
        t.resume()
        timer = t
    }

    /// Stops on the peer's own queue, so no poll is running when the handle goes away.
    public func stop() {
        queue.sync {
            timer?.cancel(); timer = nil
            connection.cancel()
            peer.destroy()
        }
    }

    /// Sends on the peer's queue and pumps at once, so the transmit does not wait for the
    /// next timer.
    public func send(channel: Int, _ data: Data) {
        queue.async { [self] in
            _ = peer.send(channel: channel, data)
            pump()
        }
    }

    /// Runs the state machine until it asks for a timeout, sending every transmit, then
    /// arms the timer for exactly when str0m wants to run again.
    public func pump() {
        while true {
            switch peer.poll(nowMicros: nowMicros) {
            case .transmit(let buffer):
                connection.send(content: Data(buffer), completion: .contentProcessed { _ in })
            case .timeout(let at):
                let delay = max(100, at - nowMicros)
                timer?.schedule(deadline: .now() + .microseconds(Int(delay)), leeway: .microseconds(200))
                return
            case .idle:
                return
            }
        }
    }

    private func receive() {
        connection.receiveMessage { [weak self] data, _, _, error in
            guard let self, error == nil else { return }
            if let data {
                data.withUnsafeBytes { _ = self.peer.feed($0, from: self.remote, nowMicros: self.nowMicros) }
                self.pump()
            }
            self.receive()
        }
    }
}
