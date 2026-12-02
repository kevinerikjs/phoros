import XCTest
import Phoros
import PhorosInput

/// `HIDKeyboard` maps HID Keyboard/Keypad usages to macOS virtual key codes and back
/// (1.8.0, BEAM-155). Pinned: a Mac viewer and a Mac host both depend on it.
final class HIDKeyboardTests: XCTestCase {
    func testLettersDigitsAndControlKeys() {
        XCTAssertEqual(HIDKeyboard.macKeyCode(forUsage: 0x04), 0x00)  // A = kVK_ANSI_A
        XCTAssertEqual(HIDKeyboard.macKeyCode(forUsage: 0x1D), 0x06)  // Z
        XCTAssertEqual(HIDKeyboard.macKeyCode(forUsage: 0x1E), 0x12)  // 1
        XCTAssertEqual(HIDKeyboard.macKeyCode(forUsage: 0x27), 0x1D)  // 0
        XCTAssertEqual(HIDKeyboard.macKeyCode(forUsage: 0x28), 0x24)  // Return
        XCTAssertEqual(HIDKeyboard.macKeyCode(forUsage: 0x29), 0x35)  // Escape
        XCTAssertEqual(HIDKeyboard.macKeyCode(forUsage: 0x2A), 0x33)  // Backspace
        XCTAssertEqual(HIDKeyboard.macKeyCode(forUsage: 0x2B), 0x30)  // Tab
        XCTAssertEqual(HIDKeyboard.macKeyCode(forUsage: 0x2C), 0x31)  // Space
        XCTAssertEqual(HIDKeyboard.macKeyCode(forUsage: 0x3A), 0x7A)  // F1
        XCTAssertEqual(HIDKeyboard.macKeyCode(forUsage: 0x45), 0x6F)  // F12
        XCTAssertEqual(HIDKeyboard.macKeyCode(forUsage: 0x4C), 0x75)  // Forward Delete
        XCTAssertEqual(HIDKeyboard.macKeyCode(forUsage: 0x50), 0x7B)  // Left
        XCTAssertEqual(HIDKeyboard.macKeyCode(forUsage: 0x52), 0x7E)  // Up
        XCTAssertNil(HIDKeyboard.macKeyCode(forUsage: 0x65), "Application key: none on a Mac")
        XCTAssertNil(HIDKeyboard.macKeyCode(forUsage: 0x00))
    }

    func testModifiersArePhysicalPositions() {
        XCTAssertEqual(HIDKeyboard.macKeyCode(forUsage: 0xE0), 0x3B)  // left Control
        XCTAssertEqual(HIDKeyboard.macKeyCode(forUsage: 0xE1), 0x38)  // left Shift
        XCTAssertEqual(HIDKeyboard.macKeyCode(forUsage: 0xE2), 0x3A)  // left Alt = Option
        XCTAssertEqual(HIDKeyboard.macKeyCode(forUsage: 0xE3), 0x37)  // left GUI = Command
        XCTAssertEqual(HIDKeyboard.macKeyCode(forUsage: 0xE7), 0x36)  // right GUI = right Command
        XCTAssertEqual(HIDKeyboard.usage(forMacKeyCode: 0x37), 0xE3)
        XCTAssertEqual(HIDKeyboard.modifier(forUsage: 0xE3)?.flag, HIDKeyboard.commandFlag)
        XCTAssertEqual(HIDKeyboard.modifier(forUsage: 0xE4)?.deviceFlag, 0x2000)
        XCTAssertEqual(HIDKeyboard.modifiers.map(\.usage), Array(0xE0...0xE7))
    }

    func testEveryMacKeyRoundTrips() {
        for entry in HIDKeyboard.table {
            guard let usage = HIDKeyboard.usage(forMacKeyCode: entry.macKeyCode) else { return XCTFail("no usage for \(entry.macKeyCode)") }
            XCTAssertEqual(HIDKeyboard.macKeyCode(forUsage: usage), entry.macKeyCode)
        }
        // Shared keys: a Mac viewer sends the first usage.
        XCTAssertEqual(HIDKeyboard.usage(forMacKeyCode: 0x2A), 0x31, "Backslash, not Non-US #")
        XCTAssertEqual(HIDKeyboard.usage(forMacKeyCode: 0x69), 0x46, "F13 position is Print Screen")
        XCTAssertNil(HIDKeyboard.usage(forMacKeyCode: 0x3F), "Fn has no usage")
    }

    func testKeyFlags() {
        XCTAssertEqual(HIDKeyboard.keyFlags(forUsage: 0x50), HIDKeyboard.numericPadFlag | HIDKeyboard.secondaryFnFlag)
        XCTAssertEqual(HIDKeyboard.keyFlags(forUsage: 0x59), HIDKeyboard.numericPadFlag)
        XCTAssertEqual(HIDKeyboard.keyFlags(forUsage: 0x3A), HIDKeyboard.secondaryFnFlag)
        XCTAssertEqual(HIDKeyboard.keyFlags(forUsage: 0x04), 0)
    }
}
