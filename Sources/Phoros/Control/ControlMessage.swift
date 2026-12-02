import Foundation

/// A JSON message exchanged during an authenticated session.
///
/// On the wire every message is `{"type": "<name>", "payload": {...}}`, with
/// `payload` omitted for messages that carry nothing. The `type` string
/// selects the payload shape, so decoding is exact: a message is either
/// understood completely or rejected with `ControlMessageError`, never
/// misread as a different message that happens to have similar fields.
///
/// Direction is noted on each case. A peer that receives a message it does
/// not expect for its role should ignore it.
public enum ControlMessage: Equatable, Sendable {
    // MARK: Session

    /// Either direction. Answer with `.pong`. Used for liveness and to
    /// measure round-trip time.
    case ping

    /// Either direction. Reply to `.ping`.
    case pong

    /// Client to host. Ask for the host's clock. Send only to a host whose
    /// `PeerCapabilities.supportsClockSync` is true.
    case clockProbe(ClockProbe)

    /// Host to client. Reply to `.clockProbe`, with the probe's fields echoed
    /// and the host's receive and send times added.
    case clockReply(ClockReply)

    /// Host to client. The host can carry media over a second transport and
    /// offers it: what kind, where to reach it, and the credentials the
    /// transport needs. A client that does not know the kind ignores the
    /// offer and keeps this connection. Experimental in 1.4.0 (Phoros 2
    /// bring-up); the shape may change before it is documented as stable.
    case transportOffer(TransportOffer)

    /// Client to host. The client's side of a `transportOffer` it accepted.
    case transportAnswer(TransportOffer)

    /// Either way. The second transport is being abandoned: media and input are back on
    /// this connection from now on. A host sends it when its watchdog sees frames go
    /// unacknowledged, a client when its side of the transport fails. Since 1.4.2.
    case transportFallback

    /// Client to host. A paired device that has Beam Anywhere asks the host to stay
    /// registered with the Anywhere server (`true`). The host persists it. `false` does not
    /// unregister, since other devices may still use it; only the host's own setting does.
    /// Send only to a host whose `PeerCapabilities.anywhereHost` is set. Since 1.8.0.
    case anywhereEnable(enabled: Bool)

    /// Client to host. Start sending media.
    case streamRequest

    /// Client to host. Stop sending media; the connection stays open.
    case streamStop

    // MARK: Quality

    /// Client to host. How well the stream is playing, 0 (unwatchable) to
    /// 1 (perfect), for the host's adaptation logic.
    case qualityFeedback(quality: Double)

    /// Client to host. Switch to this preset.
    case qualityRequest(QualityPreset)

    /// Host to client. The preset now in effect. Sent after a request and
    /// whenever auto-adaptation changes tier.
    case qualityChanged(QualityPreset)

    // MARK: Video

    /// Client to host. Crop capture to this region, or release the crop.
    case viewportLockRequest(ViewportLock)

    /// Client to host. Stop sending video; keep audio flowing. Send only to a
    /// host whose `PeerCapabilities.supportsVideoHold` is true.
    case videoPause

    /// Client to host. Resume video after `.videoPause`. The host restarts
    /// from a keyframe and resends parameter sets.
    case videoResume

    // MARK: Audio

    /// Host to client. The format of the audio that follows. Sent before the
    /// first audio packet and whenever it changes.
    case audioFormatChanged(AudioFormat)

    /// Client to host. Start or stop sending audio for this session. Not a
    /// mute: the host stops encoding. Send only to a host whose
    /// `supportsAudioToggle` is true; otherwise mute locally.
    case audioEnableRequest(enabled: Bool)

    /// Client to host. Never send video above this many bits per second, whatever the
    /// preset allows; `nil` lifts the cap. A user's ceiling for a shared or metered link.
    /// Since 1.4.1; older hosts ignore it.
    case bitrateCapRequest(bitsPerSecond: Int?)

    // MARK: Windows

    /// Client to host. Send me the windows you can capture.
    case windowListRequest

    /// Host to client. Reply to `.windowListRequest`. Only sent inside an
    /// authenticated session, because window titles are as private as the
    /// picture.
    case windowList([WindowInfo])

    /// Client to host. Capture this window, or `0` for the full display.
    case windowSelectRequest(windowID: UInt32)

    /// Host to client. What the host is capturing now. Sent after
    /// `.authSuccess` and whenever it changes from either side.
    case captureModeChanged(CaptureMode)

    // MARK: Input

    /// Client to host. A media key, a button from the host's advertised
    /// layout, typed text, a live keystroke, or a click on the stream.
    case mediaKey(MediaKeyCommand)
}

/// Why a `ControlMessage` could not be decoded.
public enum ControlMessageError: Error, Equatable, Sendable {
    /// The `type` string is not one this version knows. The sending peer is
    /// newer; ignore the message.
    case unknownType(String)

    /// A message that needs a payload arrived without one.
    case missingPayload(ControlMessage.Kind)
}

// MARK: - Payloads

/// Payload of `.viewportLockRequest`. Coordinates are normalised to 0...1 of
/// the full display currently being streamed, origin top-left.
public struct ViewportLock: Codable, Equatable, Sendable {
    public var locked: Bool
    public var x: Double
    public var y: Double
    public var width: Double
    public var height: Double

    public init(locked: Bool, x: Double = 0, y: Double = 0, width: Double = 1, height: Double = 1) {
        self.locked = locked
        self.x = x
        self.y = y
        self.width = width
        self.height = height
    }

    /// Release the crop and stream the full display.
    public static let unlocked = ViewportLock(locked: false)
}

/// Payload of `.audioFormatChanged`.
public struct AudioFormat: Codable, Equatable, Sendable {
    public var sampleRate: Double
    public var channels: Int

    public init(sampleRate: Double, channels: Int) {
        self.sampleRate = sampleRate
        self.channels = channels
    }
}

/// One capturable window, as listed by the host.
///
/// `id` is stable only for the life of that window. Clients refresh the list
/// rather than remembering ids. No thumbnails: title and app are enough to
/// choose from and keep the message small.
public struct WindowInfo: Codable, Equatable, Identifiable, Sendable {
    public var id: UInt32
    public var title: String
    public var app: String

    public init(id: UInt32, title: String, app: String) {
        self.id = id
        self.title = title
        self.app = app
    }
}

/// Payload of `.captureModeChanged`.
public struct CaptureMode: Codable, Equatable, Sendable {
    /// `true` when capturing a single window, `false` for the full display.
    public var windowMode: Bool
    public var windowID: UInt32?
    public var title: String?
    public var app: String?

    public init(windowMode: Bool, windowID: UInt32? = nil, title: String? = nil, app: String? = nil) {
        self.windowMode = windowMode
        self.windowID = windowID
        self.title = title
        self.app = app
    }

    public static let fullDisplay = CaptureMode(windowMode: false)

    public static func window(_ window: WindowInfo) -> CaptureMode {
        CaptureMode(windowMode: true, windowID: window.id, title: window.title, app: window.app)
    }
}

/// A named key the host can post as a real keyboard event.
public enum SpecialKey: String, CaseIterable, Equatable, Sendable {
    case escape
    case tab
    case leftArrow
    case upArrow
    case downArrow
    case rightArrow
    case home
    case end
    case pageUp
    case pageDown
    case forwardDelete
    case f1
    case f2
    case f3
    case f4
    case f5
    case f6
    case f7
    case f8
    case f9
    case f10
    case f11
    case f12

    public static let functionKeys: [SpecialKey] = [
        .f1, .f2, .f3, .f4, .f5, .f6, .f7, .f8, .f9, .f10, .f11, .f12
    ]
}

/// Payload of `.mediaKey`. Started as a media-key message and grew into the
/// client's general input path, which is why it has both `key` and the
/// optional fields.
public struct MediaKeyCommand: Codable, Equatable, Sendable {
    public enum Key: String, Codable, CaseIterable, Sendable {
        case playPause = "play_pause"
        case next = "next"
        case previous = "previous"
        case seekBackward = "seek_backward"
        case seekForward = "seek_forward"
    }

    /// The built-in action. A host that advertised `controls` and receives a
    /// `controlID` acts on that instead and ignores `key`.
    public var key: Key

    /// `ControlButton.id` of the pressed button, when the host advertised a
    /// layout.
    public var controlID: String?

    /// Text the person entered for a `promptsForText` button. The host types
    /// it, followed by Return.
    public var text: String?

    /// One key from the live keyboard: a character, `"\n"` for Return or
    /// `"\u{8}"` for Backspace. The host types it immediately, nothing
    /// appended.
    public var keystroke: String?

    /// Modifier mask armed for this keystroke, in the host's native encoding
    /// (Carbon `cmdKey` and friends on macOS). The host posts the key as a
    /// chord when it can map the character to a key code.
    public var keystrokeModifiers: UInt32?

    /// A named desktop key from the Beam keyboard accessory. Kept as a string
    /// on the wire so peers can ignore future values without failing to decode
    /// the rest of the media-key message.
    public var specialKey: String?

    /// A tap on the stream while a click mode is active.
    public var click: Click?

    /// A press, drag, release or scroll while a click mode is active. Only
    /// sent to hosts whose `PeerCapabilities.supportsPointer` is true.
    public var pointer: PointerEvent?

    /// One physical key going down or up, from a desktop viewer. Only sent to hosts whose
    /// `PeerCapabilities.supportsDesktopInput` is true. Since 1.8.0.
    public var keyEvent: KeyEvent?

    public init(
        key: Key,
        controlID: String? = nil,
        text: String? = nil,
        keystroke: String? = nil,
        keystrokeModifiers: UInt32? = nil,
        specialKey: SpecialKey? = nil,
        click: Click? = nil,
        pointer: PointerEvent? = nil,
        keyEvent: KeyEvent? = nil
    ) {
        self.key = key
        self.controlID = controlID
        self.text = text
        self.keystroke = keystroke
        self.keystrokeModifiers = keystrokeModifiers
        self.specialKey = specialKey?.rawValue
        self.click = click
        self.pointer = pointer
        self.keyEvent = keyEvent
    }
}

/// One physical key going down or up (`MediaKeyCommand.keyEvent`, since 1.8.0).
///
/// `usage` is the USB HID usage on the Keyboard/Keypad page (0x07): 0x04 is A, 0x28 is
/// Return, 0xE0 to 0xE7 are left Control, left Shift, left Alt, left GUI, right Control,
/// right Shift, right Alt and right GUI. The key is named by its position, not by the
/// character it types, so the host's own keyboard layout decides the character. The host
/// tracks which keys are held and posts modifiers as real modifier keys, so chords, repeats
/// and holds work like a local keyboard. A repeated `down` for a held key is an autorepeat.
/// The host releases every held key when the session ends.
///
/// `PhorosInput.HIDKeyboard` maps usages to and from macOS virtual key codes.
public struct KeyEvent: Codable, Equatable, Sendable {
    public var usage: Int
    public var down: Bool

    public init(usage: Int, down: Bool) {
        self.usage = usage
        self.down = down
    }

    /// The HID Keyboard/Keypad usages of the eight modifier keys, 0xE0 to 0xE7.
    public static let modifierUsages: ClosedRange<Int> = 0xE0...0xE7

    public var isModifier: Bool { Self.modifierUsages.contains(usage) }
}

/// The mouse buttons the wire names, in `Click.button` and `PointerEvent.button`. Kept as
/// strings on the wire; this is the typed view. `middle` goes only to hosts with
/// `supportsDesktopInput` (since 1.8.0).
public enum PointerButton: String, CaseIterable, Sendable {
    case left, right, middle
}

/// Where the person tapped, normalised to the frame the client is showing
/// (0...1, origin top-left). The host maps that through the viewport lock and
/// the captured window or display to a point on screen and clicks there.
public struct Click: Codable, Equatable, Sendable {
    public var x: Double
    public var y: Double

    /// `"left"` or `"right"`, or `"middle"` for a host with `supportsDesktopInput`.
    public var button: String

    /// 2 for the second click of a double-click, 3 for a triple-click. The
    /// host marks the click with it so apps see a real double-click. Absent
    /// means 1, and hosts without `supportsPointer` ignore it.
    public var count: Int?

    public init(x: Double, y: Double, button: String = "left", count: Int? = nil) {
        self.x = x
        self.y = y
        self.button = button
        self.count = count
    }
}

/// One step of a pointer gesture in click mode. Coordinates are normalised
/// like `Click`. A drag is `down`, any number of `move`, then `up`, all with
/// the same button. `scroll` carries a delta in points at `x`, `y`: positive
/// `dy` moves the content down, as dragging it down with a finger does.
/// `hover` (since 1.8.0, `supportsDesktopInput` hosts only) is the cursor moving with no
/// button held.
public struct PointerEvent: Codable, Equatable, Sendable {
    public enum Phase: String, Codable, Sendable {
        case down, move, up, scroll
        /// The cursor moved with no button held. Since 1.8.0.
        case hover
    }

    /// Kept as a string on the wire so a peer can ignore phases it does not know.
    public var phase: String
    public var x: Double
    public var y: Double
    /// `"left"` or `"right"`, or `"middle"` for a host with `supportsDesktopInput`.
    public var button: String?
    public var dx: Double?
    public var dy: Double?

    public init(phase: Phase, x: Double, y: Double, button: String? = nil, dx: Double? = nil, dy: Double? = nil) {
        self.phase = phase.rawValue
        self.x = x
        self.y = y
        self.button = button
        self.dx = dx
        self.dy = dy
    }

    public var knownPhase: Phase? { Phase(rawValue: phase) }

    /// The button as a `PointerButton`, nil when absent or unknown.
    public var knownButton: PointerButton? { button.flatMap(PointerButton.init(rawValue:)) }
}

/// One side of a second media transport. `kind` names the transport
/// ("rtc2": ICE, DTLS and SCTP over UDP), `address` is "ip:port" where this
/// side listens, `info` is what the transport needs from the other side, in
/// its own format (for rtc2: ICE ufrag, ICE password and DTLS fingerprint,
/// newline separated).
public struct TransportOffer: Codable, Equatable, Sendable {
    public var kind: String
    public var address: String
    public var info: String
    /// The offering host's media clock at the time of the offer, in microseconds (1.4.2,
    /// optional). RTP carries a presentation timestamp as 32 bits of 90 kHz ticks, which wraps
    /// every 13 hours, so a receiver needs one reading of the host's clock to put frames back
    /// on the full timeline that audio chunks and clock probes use. Absent from older hosts.
    public var hostMicros: Int64?
    /// ICE candidates (1.8.0, optional), each `"<typ> <ip:port>"` with `typ` one of `host`,
    /// `srflx` or `relay` (`RealtimePeer.localCandidates`). `address` stays the first host
    /// candidate, for peers that predate the list. Encoded only when set. A list that does
    /// not decode as strings is dropped rather than failing the whole offer, so a malformed
    /// list costs the extra paths, never the session.
    public var candidates: [String]?

    public init(kind: String, address: String, info: String, hostMicros: Int64? = nil, candidates: [String]? = nil) {
        self.kind = kind
        self.address = address
        self.info = info
        self.hostMicros = hostMicros
        self.candidates = candidates
    }

    private enum CodingKeys: String, CodingKey { case kind, address, info, hostMicros, candidates }

    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        kind = try c.decode(String.self, forKey: .kind)
        address = try c.decode(String.self, forKey: .address)
        info = try c.decode(String.self, forKey: .info)
        hostMicros = try c.decodeIfPresent(Int64.self, forKey: .hostMicros)
        candidates = (try? c.decodeIfPresent([String].self, forKey: .candidates)) ?? nil
    }

    public func encode(to encoder: Encoder) throws {
        var c = encoder.container(keyedBy: CodingKeys.self)
        try c.encode(kind, forKey: .kind)
        try c.encode(address, forKey: .address)
        try c.encode(info, forKey: .info)
        try c.encodeIfPresent(hostMicros, forKey: .hostMicros)
        try c.encodeIfPresent(candidates, forKey: .candidates)
    }
}

/// A clock probe: one sample for estimating the offset between two peers'
/// clocks, as in NTP. Times are microseconds of each peer's own monotonic
/// clock, the same clock as video presentation timestamps.
public struct ClockProbe: Codable, Equatable, Sendable {
    /// Matches a reply to its probe.
    public var id: UInt32
    /// The client's clock when it sent the probe.
    public var sentAt: Int64

    public init(id: UInt32, sentAt: Int64) {
        self.id = id
        self.sentAt = sentAt
    }
}

/// The host's answer to a `ClockProbe`.
public struct ClockReply: Codable, Equatable, Sendable {
    public var id: UInt32
    /// `ClockProbe.sentAt`, echoed.
    public var sentAt: Int64
    /// The host's clock when the probe arrived.
    public var receivedAt: Int64
    /// The host's clock when the reply left.
    public var repliedAt: Int64

    public init(id: UInt32, sentAt: Int64, receivedAt: Int64, repliedAt: Int64) {
        self.id = id
        self.sentAt = sentAt
        self.receivedAt = receivedAt
        self.repliedAt = repliedAt
    }
}

// MARK: - Codable

extension ControlMessage {
    /// The `type` string of each message, and the set of names this version
    /// understands.
    public enum Kind: String, Codable, CaseIterable, Sendable {
        case ping = "ping"
        case pong = "pong"
        case streamRequest = "stream_request"
        case streamStop = "stream_stop"
        case qualityFeedback = "quality_feedback"
        case qualityRequest = "quality_request"
        case qualityChanged = "quality_changed"
        case viewportLockRequest = "viewport_lock_request"
        case videoPause = "video_pause"
        case videoResume = "video_resume"
        case audioFormatChanged = "audio_format_changed"
        case audioEnableRequest = "audio_enable_request"
        case bitrateCapRequest = "bitrate_cap_request"
        case windowListRequest = "window_list_request"
        case windowList = "window_list"
        case windowSelectRequest = "window_select_request"
        case captureModeChanged = "capture_mode_changed"
        case mediaKey = "media_key"
        case clockProbe = "clock_probe"
        case clockReply = "clock_reply"
        case transportOffer = "transport_offer"
        case transportAnswer = "transport_answer"
        case transportFallback = "transport_fallback"
        case anywhereEnable = "anywhere_enable"
    }

    public var kind: Kind {
        switch self {
        case .ping: return .ping
        case .pong: return .pong
        case .streamRequest: return .streamRequest
        case .streamStop: return .streamStop
        case .qualityFeedback: return .qualityFeedback
        case .qualityRequest: return .qualityRequest
        case .qualityChanged: return .qualityChanged
        case .viewportLockRequest: return .viewportLockRequest
        case .videoPause: return .videoPause
        case .videoResume: return .videoResume
        case .audioFormatChanged: return .audioFormatChanged
        case .audioEnableRequest: return .audioEnableRequest
        case .bitrateCapRequest: return .bitrateCapRequest
        case .windowListRequest: return .windowListRequest
        case .windowList: return .windowList
        case .windowSelectRequest: return .windowSelectRequest
        case .captureModeChanged: return .captureModeChanged
        case .mediaKey: return .mediaKey
        case .clockProbe: return .clockProbe
        case .clockReply: return .clockReply
        case .transportOffer: return .transportOffer
        case .transportAnswer: return .transportAnswer
        case .transportFallback: return .transportFallback
        case .anywhereEnable: return .anywhereEnable
        }
    }
}

extension ControlMessage: Codable {
    private enum CodingKeys: String, CodingKey { case type, payload }

    // Single-field payloads keep their historical wrapper objects on the wire.
    private struct QualityValue: Codable { var quality: Double }
    private struct PresetValue: Codable { var preset: QualityPreset }
    private struct EnabledValue: Codable { var enabled: Bool }
    private struct BitrateCapValue: Codable { var bitsPerSecond: Int? }
    private struct WindowsValue: Codable { var windows: [WindowInfo] }
    private struct WindowIDValue: Codable { var windowID: UInt32 }

    public init(from decoder: Decoder) throws {
        let container = try decoder.container(keyedBy: CodingKeys.self)
        let typeName = try container.decode(String.self, forKey: .type)
        guard let kind = Kind(rawValue: typeName) else {
            throw ControlMessageError.unknownType(typeName)
        }

        func payload<T: Decodable>(_: T.Type) throws -> T {
            guard let value = try container.decodeIfPresent(T.self, forKey: .payload) else {
                throw ControlMessageError.missingPayload(kind)
            }
            return value
        }

        switch kind {
        case .ping: self = .ping
        case .pong: self = .pong
        case .streamRequest: self = .streamRequest
        case .streamStop: self = .streamStop
        case .videoPause: self = .videoPause
        case .videoResume: self = .videoResume
        case .windowListRequest: self = .windowListRequest
        case .qualityFeedback: self = .qualityFeedback(quality: try payload(QualityValue.self).quality)
        case .qualityRequest: self = .qualityRequest(try payload(PresetValue.self).preset)
        case .qualityChanged: self = .qualityChanged(try payload(PresetValue.self).preset)
        case .viewportLockRequest: self = .viewportLockRequest(try payload(ViewportLock.self))
        case .audioFormatChanged: self = .audioFormatChanged(try payload(AudioFormat.self))
        case .audioEnableRequest: self = .audioEnableRequest(enabled: try payload(EnabledValue.self).enabled)
        case .bitrateCapRequest: self = .bitrateCapRequest(bitsPerSecond: try container.decodeIfPresent(BitrateCapValue.self, forKey: .payload)?.bitsPerSecond)
        case .windowList: self = .windowList(try payload(WindowsValue.self).windows)
        case .windowSelectRequest: self = .windowSelectRequest(windowID: try payload(WindowIDValue.self).windowID)
        case .captureModeChanged: self = .captureModeChanged(try payload(CaptureMode.self))
        case .mediaKey: self = .mediaKey(try payload(MediaKeyCommand.self))
        case .clockProbe: self = .clockProbe(try payload(ClockProbe.self))
        case .clockReply: self = .clockReply(try payload(ClockReply.self))
        case .transportOffer: self = .transportOffer(try payload(TransportOffer.self))
        case .transportAnswer: self = .transportAnswer(try payload(TransportOffer.self))
        case .transportFallback: self = .transportFallback
        case .anywhereEnable: self = .anywhereEnable(enabled: try payload(EnabledValue.self).enabled)
        }
    }

    public func encode(to encoder: Encoder) throws {
        var container = encoder.container(keyedBy: CodingKeys.self)
        try container.encode(kind, forKey: .type)

        switch self {
        case .ping, .pong, .streamRequest, .streamStop, .videoPause, .videoResume, .windowListRequest, .transportFallback:
            break
        case .qualityFeedback(let quality):
            try container.encode(QualityValue(quality: quality), forKey: .payload)
        case .qualityRequest(let preset), .qualityChanged(let preset):
            try container.encode(PresetValue(preset: preset), forKey: .payload)
        case .viewportLockRequest(let lock):
            try container.encode(lock, forKey: .payload)
        case .audioFormatChanged(let format):
            try container.encode(format, forKey: .payload)
        case .audioEnableRequest(let enabled), .anywhereEnable(let enabled):
            try container.encode(EnabledValue(enabled: enabled), forKey: .payload)
        case .bitrateCapRequest(let bitsPerSecond):
            try container.encode(BitrateCapValue(bitsPerSecond: bitsPerSecond), forKey: .payload)
        case .windowList(let windows):
            try container.encode(WindowsValue(windows: windows), forKey: .payload)
        case .windowSelectRequest(let windowID):
            try container.encode(WindowIDValue(windowID: windowID), forKey: .payload)
        case .captureModeChanged(let mode):
            try container.encode(mode, forKey: .payload)
        case .clockProbe(let probe):
            try container.encode(probe, forKey: .payload)
        case .clockReply(let reply):
            try container.encode(reply, forKey: .payload)
        case .transportOffer(let offer), .transportAnswer(let offer):
            try container.encode(offer, forKey: .payload)
        case .mediaKey(let command):
            try container.encode(command, forKey: .payload)
        }
    }
}
