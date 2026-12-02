import Foundation

/// The USB HID Keyboard/Keypad page (0x07) as `MediaKeyCommand.keyEvent` carries it, and
/// its mapping to and from macOS virtual key codes (`kVK_*` in Carbon's `Events.h`).
///
/// A desktop viewer names physical keys, not characters: a viewer on macOS turns
/// `NSEvent.keyCode` into a usage with `usage(forMacKeyCode:)`, and a macOS host turns the
/// usage back with `macKeyCode(forUsage:)` and posts it, so its own keyboard layout picks
/// the character. GUI (0xE3, 0xE7) is Command on a Mac and the Windows key on Windows;
/// Alt (0xE2, 0xE6) is Option.
///
/// Pure tables, no AppKit, pinned by tests.
public enum HIDKeyboard {
    /// One modifier key: its usage, macOS key code, the device-independent flag bit it sets
    /// (`CGEventFlags` / `NSEvent.ModifierFlags` raw value) and the device-dependent bit that
    /// tells left from right (`NX_DEVICE*KEYMASK`).
    public struct Modifier: Equatable, Sendable {
        public let usage: Int
        public let macKeyCode: UInt16
        public let flag: UInt64
        public let deviceFlag: UInt64
    }

    // Device-independent masks, as CGEventFlags.
    public static let controlFlag: UInt64 = 0x0004_0000
    public static let shiftFlag: UInt64 = 0x0002_0000
    public static let optionFlag: UInt64 = 0x0008_0000
    public static let commandFlag: UInt64 = 0x0010_0000
    public static let capsLockFlag: UInt64 = 0x0001_0000
    public static let numericPadFlag: UInt64 = 0x0020_0000
    public static let secondaryFnFlag: UInt64 = 0x0080_0000

    /// The eight modifier keys, left Control (0xE0) to right GUI (0xE7).
    public static let modifiers: [Modifier] = [
        Modifier(usage: 0xE0, macKeyCode: 0x3B, flag: controlFlag, deviceFlag: 0x0000_0001),
        Modifier(usage: 0xE1, macKeyCode: 0x38, flag: shiftFlag, deviceFlag: 0x0000_0002),
        Modifier(usage: 0xE2, macKeyCode: 0x3A, flag: optionFlag, deviceFlag: 0x0000_0020),
        Modifier(usage: 0xE3, macKeyCode: 0x37, flag: commandFlag, deviceFlag: 0x0000_0008),
        Modifier(usage: 0xE4, macKeyCode: 0x3E, flag: controlFlag, deviceFlag: 0x0000_2000),
        Modifier(usage: 0xE5, macKeyCode: 0x3C, flag: shiftFlag, deviceFlag: 0x0000_0004),
        Modifier(usage: 0xE6, macKeyCode: 0x3D, flag: optionFlag, deviceFlag: 0x0000_0040),
        Modifier(usage: 0xE7, macKeyCode: 0x36, flag: commandFlag, deviceFlag: 0x0000_0010),
    ]

    /// The modifier for a usage, nil for any other key.
    public static func modifier(forUsage usage: Int) -> Modifier? {
        modifiers.first { $0.usage == usage }
    }

    /// The modifier for a macOS key code, nil for any other key.
    public static func modifier(forMacKeyCode code: UInt16) -> Modifier? {
        modifiers.first { $0.macKeyCode == code }
    }

    /// Usage 0x39, Caps Lock. A Mac reports it as a toggle (one flags-changed event per
    /// press, no release), so a viewer sends a press and a release for each.
    public static let capsLockUsage = 0x39

    /// The macOS virtual key code for a usage, nil for a usage a Mac keyboard has no key for.
    public static func macKeyCode(forUsage usage: Int) -> UInt16? {
        if let modifier = modifier(forUsage: usage) { return modifier.macKeyCode }
        return usageToMac[usage]
    }

    /// The usage for a macOS virtual key code, nil for a key with no usage (Fn).
    public static func usage(forMacKeyCode code: UInt16) -> Int? {
        if let modifier = modifier(forMacKeyCode: code) { return modifier.usage }
        return macToUsage[code]
    }

    /// Extra flags macOS sets on a key event for this usage: numeric pad for the arrows and
    /// the keypad, secondary Fn for the arrows, the function keys and the navigation block.
    public static func keyFlags(forUsage usage: Int) -> UInt64 {
        switch usage {
        case 0x4F...0x52: return numericPadFlag | secondaryFnFlag      // arrows
        case 0x53...0x63, 0x67, 0x85: return numericPadFlag           // keypad
        case 0x3A...0x45, 0x68...0x6F, 0x46...0x4E: return secondaryFnFlag  // F keys, nav block
        default: return 0
        }
    }

    /// Every non-modifier key, in usage order. Where two usages share a Mac key (Backslash
    /// and Non-US #, Print Screen and F13), the first is the one a Mac viewer sends.
    public static let table: [(usage: Int, macKeyCode: UInt16)] = [
        (0x04, 0x00), (0x05, 0x0B), (0x06, 0x08), (0x07, 0x02), (0x08, 0x0E), (0x09, 0x03),  // a-f
        (0x0A, 0x05), (0x0B, 0x04), (0x0C, 0x22), (0x0D, 0x26), (0x0E, 0x28), (0x0F, 0x25),  // g-l
        (0x10, 0x2E), (0x11, 0x2D), (0x12, 0x1F), (0x13, 0x23), (0x14, 0x0C), (0x15, 0x0F),  // m-r
        (0x16, 0x01), (0x17, 0x11), (0x18, 0x20), (0x19, 0x09), (0x1A, 0x0D), (0x1B, 0x07),  // s-x
        (0x1C, 0x10), (0x1D, 0x06),                                                          // y-z
        (0x1E, 0x12), (0x1F, 0x13), (0x20, 0x14), (0x21, 0x15), (0x22, 0x17),                // 1-5
        (0x23, 0x16), (0x24, 0x1A), (0x25, 0x1C), (0x26, 0x19), (0x27, 0x1D),                // 6-0
        (0x28, 0x24),  // Return
        (0x29, 0x35),  // Escape
        (0x2A, 0x33),  // Backspace (Delete)
        (0x2B, 0x30),  // Tab
        (0x2C, 0x31),  // Space
        (0x2D, 0x1B), (0x2E, 0x18), (0x2F, 0x21), (0x30, 0x1E), (0x31, 0x2A),  // - = [ ] \
        (0x32, 0x2A),  // Non-US # (the ISO key left of Return)
        (0x33, 0x29), (0x34, 0x27), (0x35, 0x32), (0x36, 0x2B), (0x37, 0x2F), (0x38, 0x2C),  // ; ' ` , . /
        (0x39, 0x39),  // Caps Lock
        (0x3A, 0x7A), (0x3B, 0x78), (0x3C, 0x63), (0x3D, 0x76), (0x3E, 0x60), (0x3F, 0x61),  // F1-F6
        (0x40, 0x62), (0x41, 0x64), (0x42, 0x65), (0x43, 0x6D), (0x44, 0x67), (0x45, 0x6F),  // F7-F12
        (0x46, 0x69),  // Print Screen = F13
        (0x47, 0x6B),  // Scroll Lock = F14
        (0x48, 0x71),  // Pause = F15
        (0x49, 0x72),  // Insert = Help
        (0x4A, 0x73), (0x4B, 0x74), (0x4C, 0x75), (0x4D, 0x77), (0x4E, 0x79),  // Home PgUp FwdDel End PgDn
        (0x4F, 0x7C), (0x50, 0x7B), (0x51, 0x7D), (0x52, 0x7E),                // Right Left Down Up
        (0x53, 0x47),  // Num Lock = Keypad Clear
        (0x54, 0x4B), (0x55, 0x43), (0x56, 0x4E), (0x57, 0x45), (0x58, 0x4C),  // KP / * - + Enter
        (0x59, 0x53), (0x5A, 0x54), (0x5B, 0x55), (0x5C, 0x56), (0x5D, 0x57),  // KP 1-5
        (0x5E, 0x58), (0x5F, 0x59), (0x60, 0x5B), (0x61, 0x5C), (0x62, 0x52),  // KP 6-9 0
        (0x63, 0x41),  // KP .
        (0x64, 0x0A),  // Non-US \ (ISO Section)
        (0x67, 0x51),  // KP =
        (0x68, 0x69), (0x69, 0x6B), (0x6A, 0x71), (0x6B, 0x6A),                // F13-F16
        (0x6C, 0x40), (0x6D, 0x4F), (0x6E, 0x50), (0x6F, 0x5A),                // F17-F20
        (0x7F, 0x4A), (0x80, 0x48), (0x81, 0x49),                              // Mute VolUp VolDown
        (0x85, 0x5F),  // KP , (JIS)
        (0x87, 0x5E),  // International1, JIS Ro
        (0x89, 0x5D),  // International3, JIS Yen
        (0x90, 0x68),  // LANG1, JIS Kana
        (0x91, 0x66),  // LANG2, JIS Eisu
    ]

    private static let usageToMac: [Int: UInt16] = {
        var map: [Int: UInt16] = [:]
        for entry in table { map[entry.usage] = entry.macKeyCode }
        return map
    }()

    private static let macToUsage: [UInt16: Int] = {
        var map: [UInt16: Int] = [:]
        for entry in table where map[entry.macKeyCode] == nil { map[entry.macKeyCode] = entry.usage }
        return map
    }()
}
