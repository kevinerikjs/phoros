import XCTest
@testable import Phoros

/// The three Beam Anywhere additions (1.8.0), pinned per compatibility.md: each is optional,
/// absent unless set, and an older peer's JSON still decodes to the same values.
final class AnywhereWireTests: XCTestCase {
    private func json(_ value: some Encodable) throws -> [String: Any] {
        try JSONSerialization.jsonObject(with: try JSONEncoder().encode(value)) as! [String: Any]
    }

    // MARK: TransportOffer.candidates

    func testOfferWithCandidatesEncodesThePinnedShape() throws {
        let offer = ControlMessage.transportOffer(TransportOffer(
            kind: "rtc2", address: "192.168.1.2:7981", info: "u\np\nab", hostMicros: 5,
            candidates: ["host 192.168.1.2:7981", "srflx 203.0.113.4:61000", "relay 104.30.148.39:63105"]
        ))
        let pinned = #"{"type":"transport_offer","payload":{"kind":"rtc2","address":"192.168.1.2:7981","info":"u\np\nab","hostMicros":5,"candidates":["host 192.168.1.2:7981","srflx 203.0.113.4:61000","relay 104.30.148.39:63105"]}}"#
        let expected = try JSONSerialization.jsonObject(with: Data(pinned.utf8)) as! NSDictionary
        XCTAssertEqual(try json(offer) as NSDictionary, expected)
        XCTAssertEqual(try JSONDecoder().decode(ControlMessage.self, from: Data(pinned.utf8)), offer)
    }

    func testCandidatesAreOmittedWhenNil() throws {
        let payload = try json(TransportOffer(kind: "rtc2", address: "a:1", info: "i"))
        XCTAssertEqual(Set(payload.keys), ["kind", "address", "info"])
        let answer = try json(ControlMessage.transportAnswer(TransportOffer(kind: "rtc2", address: "a:1", info: "i", candidates: [])))
        XCTAssertEqual((answer["payload"] as? [String: Any])?["candidates"] as? [String], [], "an empty list is sent as is")
    }

    func testOfferFromAnOlderHostHasNoCandidates() throws {
        let old = #"{"type":"transport_offer","payload":{"kind":"rtc2","address":"192.168.1.2:40000","info":"u\np\nab"}}"#
        guard case .transportOffer(let offer) = try JSONDecoder().decode(ControlMessage.self, from: Data(old.utf8)) else { return XCTFail() }
        XCTAssertNil(offer.candidates)
    }

    func testMalformedCandidatesAreDroppedNotFatal() throws {
        for bad in [#""candidates":"host 1.2.3.4:5""#, #""candidates":[1,2]"#, #""candidates":{"a":1}"#] {
            let text = #"{"type":"transport_answer","payload":{"kind":"rtc2","address":"a:1","info":"i","# + bad + "}}"
            guard case .transportAnswer(let answer) = try JSONDecoder().decode(ControlMessage.self, from: Data(text.utf8)) else { return XCTFail(text) }
            XCTAssertNil(answer.candidates, text)
            XCTAssertEqual(answer.address, "a:1")
        }
    }

    func testRequiredOfferFieldsStayRequired() {
        let missing = #"{"type":"transport_offer","payload":{"kind":"rtc2","info":"i","candidates":[]}}"#
        XCTAssertThrowsError(try JSONDecoder().decode(ControlMessage.self, from: Data(missing.utf8)))
    }

    // MARK: anywhereHost

    func testAnywhereHostDecodesOnPairAndAuthSuccess() throws {
        for type in ["pair_success", "auth_success"] {
            let text = #"{"type":"\#(type)","anywhereHost":"0123456789abcdef0123456789abcdef"}"#
            let message = try JSONDecoder().decode(PairingMessage.self, from: Data(text.utf8))
            XCTAssertEqual(message.anywhereHost, "0123456789abcdef0123456789abcdef")
            XCTAssertEqual(PeerCapabilities(message).anywhereHost, "0123456789abcdef0123456789abcdef")
        }
        let older = try JSONDecoder().decode(PairingMessage.self, from: Data(#"{"type":"auth_success"}"#.utf8))
        XCTAssertNil(PeerCapabilities(older).anywhereHost, "absent: no Beam Anywhere on this host")
        let empty = try JSONDecoder().decode(PairingMessage.self, from: Data(#"{"type":"auth_success","anywhereHost":""}"#.utf8))
        XCTAssertNil(PeerCapabilities(empty).anywhereHost)
    }

    func testAnywhereHostKeyIsPinnedAndOmittedWhenNil() throws {
        XCTAssertFalse(try json(PairingMessage(type: .authSuccess)).keys.contains("anywhereHost"))
        let sent = try json(PairingMessage(type: .pairSuccess, anywhereHost: "ab"))
        XCTAssertEqual(sent["anywhereHost"] as? String, "ab")
        XCTAssertEqual(sent["type"] as? String, "pair_success")
    }

    // MARK: anywhere_enable

    func testAnywhereEnableBothValues() throws {
        for enabled in [true, false] {
            let text = #"{"type":"anywhere_enable","payload":{"enabled":\#(enabled)}}"#
            XCTAssertEqual(try JSONDecoder().decode(ControlMessage.self, from: Data(text.utf8)), .anywhereEnable(enabled: enabled))
        }
        XCTAssertThrowsError(try JSONDecoder().decode(ControlMessage.self, from: Data(#"{"type":"anywhere_enable"}"#.utf8))) { error in
            XCTAssertEqual(error as? ControlMessageError, .missingPayload(.anywhereEnable))
        }
    }
}
