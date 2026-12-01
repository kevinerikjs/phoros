import XCTest
@testable import Phoros

/// `hostPlatform` (1.8.0) is additive: absent from Beacon for Mac, `windows` from Windows.
final class HostPlatformTests: XCTestCase {
    func testDecodesWindowsAndAbsent() throws {
        let windows = try JSONDecoder().decode(PairingMessage.self, from: Data(#"{"type":"auth_success","hostPlatform":"windows"}"#.utf8))
        XCTAssertEqual(PeerCapabilities(windows).hostPlatform, "windows")
        let mac = try JSONDecoder().decode(PairingMessage.self, from: Data(#"{"type":"auth_success"}"#.utf8))
        XCTAssertNil(PeerCapabilities(mac).hostPlatform)
    }

    func testOmittedWhenNil() throws {
        let json = String(data: try JSONEncoder().encode(PairingMessage(type: .authSuccess)), encoding: .utf8) ?? ""
        XCTAssertFalse(json.contains("hostPlatform"))
    }
}
