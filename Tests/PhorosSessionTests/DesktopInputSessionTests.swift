import XCTest
import Phoros
import PhorosSession

/// `HostCapabilities.supportsDesktopInput` and `ClientCapabilities.clientKind` (1.8.0, BEAM-155).
final class DesktopInputSessionTests: XCTestCase {
    func testHostAdvertisesDesktopInputOnlyWhenSet() {
        var pairing = PairingHost(capabilities: HostCapabilities(deviceName: "Mac", supportsDesktopInput: true))
        _ = pairing.begin(hello: PairingMessage(type: .hello, deviceID: "d"), code: "123456")
        guard case .paired(_, let reply) = pairing.verify(PairingMessage(type: .codeVerify, code: "123456")) else {
            return XCTFail("not paired")
        }
        XCTAssertEqual(reply.supportsDesktopInput, true)

        var plain = PairingHost(capabilities: HostCapabilities(deviceName: "Mac"))
        _ = plain.begin(hello: PairingMessage(type: .hello, deviceID: "d"), code: "123456")
        guard case .paired(_, let older) = plain.verify(PairingMessage(type: .codeVerify, code: "123456")) else {
            return XCTFail("not paired")
        }
        XCTAssertNil(older.supportsDesktopInput, "absent, not false, from a host without it")
        XCTAssertNil(older.inputNeedsPermission)
    }

    func testInputNeedsPermissionReachesTheClient() {
        let secret = SharedSecret.generate()
        let client = ClientCapabilities(deviceName: "Viewer", deviceID: "v", clientKind: "beacon-mac")
        let outcome = HostAuthenticator.authenticate(
            client.authRequest(secret: secret),
            storedSecret: { $0 == "v" ? secret : nil },
            capabilities: HostCapabilities(supportsDesktopInput: true, inputNeedsPermission: true)
        )
        guard case .authenticated(let session) = outcome else { return XCTFail("not authenticated") }
        XCTAssertEqual(session.reply.inputNeedsPermission, true)
        let data = try? JSONEncoder().encode(session.reply)
        let decoded = data.flatMap { try? JSONDecoder().decode(PairingMessage.self, from: $0) }
        XCTAssertEqual(decoded.map(PeerCapabilities.init)?.inputNeedsPermission, true)
        XCTAssertEqual(PeerCapabilities(PairingMessage(type: .authSuccess)).inputNeedsPermission, false)
    }

    func testAuthSuccessCarriesDesktopInputAndClientKindReachesTheHost() {
        let secret = SharedSecret.generate()
        let client = ClientCapabilities(deviceName: "Viewer", deviceID: "v", clientKind: "beacon-mac")
        let outcome = HostAuthenticator.authenticate(
            client.authRequest(secret: secret),
            storedSecret: { $0 == "v" ? secret : nil },
            capabilities: HostCapabilities(supportsDesktopInput: true)
        )
        guard case .authenticated(let session) = outcome else { return XCTFail("not authenticated") }
        XCTAssertEqual(session.reply.supportsDesktopInput, true)
        XCTAssertEqual(session.peer.clientKind, "beacon-mac")
        XCTAssertEqual(client.hello().clientKind, "beacon-mac")
        XCTAssertNil(ClientCapabilities(deviceName: "Beam", deviceID: "b").hello().clientKind)
    }
}
