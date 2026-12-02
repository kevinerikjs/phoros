import Foundation
import XCTest
@testable import PhorosCore

/// The Beam Anywhere surface of `RealtimePeer` (1.8.0): ICE servers, candidates, path stats.
/// The relay itself is exercised by the Rust suite (tests/turn_relay.rs) against a TURN
/// server; here, the Swift wrapper and the paths that need no server.
final class ICEServerTests: XCTestCase {
    func testWithoutServersOnlyTheHostCandidate() throws {
        let peer = try XCTUnwrap(RealtimePeer(isHost: true, localAddress: "127.0.0.1:39301"))
        defer { peer.destroy() }
        XCTAssertEqual(peer.setICEServers(json: "{nope"), 7 /* PHOROS_ERR_INVALID */)
        XCTAssertEqual(peer.runOwnSocket(), 0)
        XCTAssertTrue(peer.waitForCandidates(timeout: 0))
        XCTAssertEqual(peer.localCandidates, ["host 127.0.0.1:39301"])
        XCTAssertEqual(peer.iceStats, RealtimeICEStats())
        XCTAssertNil(peer.pathType)
        XCTAssertEqual(peer.setICEServers(json: "[]"), 7 /* PHOROS_ERR_INVALID */, "too late after runOwnSocket")
    }

    func testTwoPeersWithCandidateListsConnectOnTheHostPath() throws {
        // STUN pointed at a socket that never answers: gathering gives up at its 1.5 s budget
        // with the host candidate, and the session runs on it.
        let silent = socket(AF_INET, SOCK_DGRAM, 0)
        defer { close(silent) }
        var address = sockaddr_in()
        address.sin_family = sa_family_t(AF_INET)
        address.sin_addr.s_addr = inet_addr("127.0.0.1")
        address.sin_port = 0
        _ = withUnsafePointer(to: &address) { $0.withMemoryRebound(to: sockaddr.self, capacity: 1) { Darwin.bind(silent, $0, socklen_t(MemoryLayout<sockaddr_in>.size)) } }
        var length = socklen_t(MemoryLayout<sockaddr_in>.size)
        _ = withUnsafeMutablePointer(to: &address) { $0.withMemoryRebound(to: sockaddr.self, capacity: 1) { getsockname(silent, $0, &length) } }
        let port = UInt16(bigEndian: address.sin_port)
        let servers: [[String: Any]] = [["urls": ["stun:127.0.0.1:\(port)"]]]

        let host = try XCTUnwrap(RealtimePeer(isHost: true, localAddress: "127.0.0.1:39311"))
        let client = try XCTUnwrap(RealtimePeer(isHost: false, localAddress: "127.0.0.1:39312"))
        defer { client.destroy(); host.destroy() }
        let gathered = expectation(description: "gathered event"); gathered.expectedFulfillmentCount = 2
        let connected = expectation(description: "connected"); connected.expectedFulfillmentCount = 2
        for peer in [host, client] {
            peer.onEvent = { event in
                if case .gathered(let n) = event { XCTAssertEqual(n, 1); gathered.fulfill() }
                if case .connected = event { connected.fulfill() }
            }
            XCTAssertEqual(peer.setICEServers(servers), 0)
            XCTAssertEqual(peer.runOwnSocket(), 0)
        }
        XCTAssertTrue(host.waitForCandidates())
        XCTAssertTrue(client.waitForCandidates())
        wait(for: [gathered], timeout: 1)
        XCTAssertEqual(host.localCandidates, ["host 127.0.0.1:39311"])
        client.setRemote(info: host.localInfo, address: "127.0.0.1:39311", nowMicros: 0)
        XCTAssertEqual(client.addRemoteCandidates(host.localCandidates + ["tcp 1.2.3.4:5"]), 0, "the address's candidate is already known, the bad line skipped")
        host.setRemote(info: client.localInfo, address: "127.0.0.1:39312", nowMicros: 0)
        XCTAssertEqual(host.addRemoteCandidates(["srflx 127.0.0.1:39312"]), 1)
        wait(for: [connected], timeout: 5)
        let deadline = Date().addingTimeInterval(2)
        while host.pathType == nil, Date() < deadline { Thread.sleep(forTimeInterval: 0.01) }
        XCTAssertEqual(host.pathType, "host")
        XCTAssertEqual(host.relayedBytesSent, 0)
        XCTAssertFalse(host.iceStats.isRelayed)
    }
}
