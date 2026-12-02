import XCTest
import Phoros

/// The Beacon viewer additions (1.8.0, BEAM-155): `clientKind`, `supportsDesktopInput`,
/// `media_key.keyEvent`, pointer phase `hover` and button `middle`. All optional and
/// ignorable. These fixtures pin the JSON that Beacon for Mac and Beacon for Windows share.
final class DesktopInputWireTests: XCTestCase {
    private func json(_ value: some Encodable) throws -> [String: Any] {
        try JSONSerialization.jsonObject(with: JSONEncoder().encode(value)) as? [String: Any] ?? [:]
    }

    private func control(_ text: String) throws -> ControlMessage {
        try JSONDecoder().decode(ControlMessage.self, from: Data(text.utf8))
    }

    // MARK: clientKind

    func testClientKindOnHelloAndAuthRequest() throws {
        for type in ["hello", "auth_request"] {
            let message = try JSONDecoder().decode(PairingMessage.self, from: Data(#"{"type":"\#(type)","deviceID":"d","clientKind":"beacon-mac"}"#.utf8))
            XCTAssertEqual(message.clientKind, "beacon-mac")
            XCTAssertEqual(PeerCapabilities(message).clientKind, "beacon-mac")
        }
        let windows = try JSONDecoder().decode(PairingMessage.self, from: Data(#"{"type":"auth_request","clientKind":"beacon-windows"}"#.utf8))
        XCTAssertEqual(PeerCapabilities(windows).clientKind, "beacon-windows")
        let beam = try JSONDecoder().decode(PairingMessage.self, from: Data(#"{"type":"auth_request"}"#.utf8))
        XCTAssertNil(PeerCapabilities(beam).clientKind, "absent: Beam")
        let empty = try JSONDecoder().decode(PairingMessage.self, from: Data(#"{"type":"hello","clientKind":""}"#.utf8))
        XCTAssertNil(PeerCapabilities(empty).clientKind)
    }

    func testClientKindOmittedWhenNil() throws {
        XCTAssertFalse(try json(PairingMessage(type: .hello)).keys.contains("clientKind"))
        XCTAssertEqual(try json(PairingMessage(type: .hello, clientKind: "beacon-mac"))["clientKind"] as? String, "beacon-mac")
    }

    // MARK: supportsDesktopInput

    func testSupportsDesktopInputOnPairAndAuthSuccess() throws {
        for type in ["pair_success", "auth_success"] {
            let message = try JSONDecoder().decode(PairingMessage.self, from: Data(#"{"type":"\#(type)","supportsDesktopInput":true}"#.utf8))
            XCTAssertEqual(message.supportsDesktopInput, true)
            XCTAssertTrue(PeerCapabilities(message).supportsDesktopInput)
        }
        let older = try JSONDecoder().decode(PairingMessage.self, from: Data(#"{"type":"auth_success","supportsPointer":true}"#.utf8))
        XCTAssertFalse(PeerCapabilities(older).supportsDesktopInput, "absence is never optimistic")
    }

    func testSupportsDesktopInputOmittedWhenNil() throws {
        XCTAssertFalse(try json(PairingMessage(type: .authSuccess)).keys.contains("supportsDesktopInput"))
        XCTAssertEqual(try json(PairingMessage(type: .authSuccess, supportsDesktopInput: true))["supportsDesktopInput"] as? Bool, true)
    }

    // MARK: keyEvent

    func testKeyEventIsPinned() throws {
        let down = ControlMessage.mediaKey(MediaKeyCommand(key: .playPause, keyEvent: KeyEvent(usage: 0x04, down: true)))
        XCTAssertEqual(try control(#"{"type":"media_key","payload":{"key":"play_pause","keyEvent":{"usage":4,"down":true}}}"#), down)
        let up = try control(#"{"type":"media_key","payload":{"key":"play_pause","keyEvent":{"usage":227,"down":false}}}"#)
        guard case .mediaKey(let payload) = up else { return XCTFail("not a media key") }
        XCTAssertEqual(payload.keyEvent, KeyEvent(usage: 0xE3, down: false))
        XCTAssertEqual(payload.keyEvent?.isModifier, true)

        let encoded = try json(down)
        let body = encoded["payload"] as? [String: Any]
        XCTAssertEqual(body?.keys.sorted(), ["key", "keyEvent"])
        let event = body?["keyEvent"] as? [String: Any]
        XCTAssertEqual(event?["usage"] as? Int, 4)
        XCTAssertEqual(event?["down"] as? Bool, true)
    }

    func testKeyEventIsOptional() throws {
        let plain = try control(#"{"type":"media_key","payload":{"key":"next"}}"#)
        guard case .mediaKey(let payload) = plain else { return XCTFail("not a media key") }
        XCTAssertNil(payload.keyEvent)
        XCTAssertFalse(try json(ControlMessage.mediaKey(MediaKeyCommand(key: .next))).description.contains("keyEvent"))
    }

    func testModifierUsages() {
        XCTAssertEqual(KeyEvent.modifierUsages, 0xE0...0xE7)
        XCTAssertFalse(KeyEvent(usage: 0x28, down: true).isModifier)
    }

    // MARK: hover and middle

    func testHoverAndMiddleArePinned() throws {
        let hover = ControlMessage.mediaKey(MediaKeyCommand(key: .playPause, pointer: PointerEvent(phase: .hover, x: 0.25, y: 0.75)))
        XCTAssertEqual(try control(#"{"type":"media_key","payload":{"key":"play_pause","pointer":{"phase":"hover","x":0.25,"y":0.75}}}"#), hover)
        guard case .mediaKey(let moved) = hover else { return XCTFail("not a media key") }
        XCTAssertEqual(moved.pointer?.knownPhase, .hover)

        let middle = try control(#"{"type":"media_key","payload":{"key":"play_pause","pointer":{"phase":"down","x":0.5,"y":0.5,"button":"middle"}}}"#)
        guard case .mediaKey(let pressed) = middle else { return XCTFail("not a media key") }
        XCTAssertEqual(pressed.pointer?.button, "middle")
        XCTAssertEqual(pressed.pointer?.knownButton, .middle)
        XCTAssertEqual(PointerButton.allCases.map(\.rawValue), ["left", "right", "middle"])
    }

    func testDoubleClickDownCarriesClickCount() throws {
        let message = try control(#"{"type":"media_key","payload":{"key":"play_pause","click":{"x":0.5,"y":0.5,"button":"left","count":2},"pointer":{"phase":"down","x":0.5,"y":0.5,"button":"left"}}}"#)
        guard case .mediaKey(let payload) = message else { return XCTFail("not a media key") }
        XCTAssertEqual(payload.click?.count, 2)
        XCTAssertEqual(payload.pointer?.knownPhase, .down)
    }
}
