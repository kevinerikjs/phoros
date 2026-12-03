# Changelog

## 1.8.0

Protocol version stays 1. Additive on the wire. Two source changes for exhaustive switches.

- Beam Anywhere (BEAM-154). A paired device can reach its host from any network through the Anywhere server, with rtc2 media direct through NAT or through TURN.
  - Wire: `anywhereHost` on `pair_success` and `auth_success` (`PairingMessage`, `PeerCapabilities`); `ControlMessage.anywhereEnable(enabled:)` (`anywhere_enable`); `TransportOffer.candidates`, the ICE candidates as `"<typ> <ip:port>"`, encoded only when set and dropped rather than fatal when malformed. All three are optional and ignorable, pinned by fixture tests. See [wire-format.md](docs/wire-format.md).
  - `PhorosCore`: `RealtimePeer.setICEServers(json:)` (WebRTC `iceServers` JSON, before `runOwnSocket`), `waitForCandidates(timeout:)`, `localCandidates`, `addRemoteCandidates(_:)`, `iceStats` (`RealtimeICEStats`: `pathType`, `remotePathType`, `relayedBytes` (bytes sent on the selected pair while either end is a relay, the usage number), `relayedBytesSent`, `remoteRelayBytesSent`, `isRelayed`), and `PeerEvent.gathered(candidates:)`. The core's own socket does STUN for a server-reflexive candidate and TURN over UDP for a relay candidate (long-term credentials, permissions, channels, refreshes, deallocation on destroy). A host with ICE servers runs full ICE instead of ICE lite. Without ICE servers nothing changes. See [realtime.md](docs/realtime.md#ice-servers-candidates-and-the-relay).
  - C ABI: `phoros_peer_set_ice_servers`, `phoros_peer_wait_gathered`, `phoros_peer_local_candidates`, `phoros_peer_add_remote_candidates`, `phoros_peer_ice_stats`, `PHOROS_PEER_EVENT_GATHERED`, `PHOROS_ERR_INVALID`.
  - `PhorosNetwork`: `PhorosConnection(pipe:)` runs the v1 connection over any `PhorosBytePipe`, with the same framing, encryption and callbacks; TCP is unchanged and the existing initializers keep working. `PhorosWebSocketPipe` is the Anywhere one: binary messages of at most 64 KiB, the stream joined back on receive, text messages to `onText`, `sendText`, custom request headers, and `readyMessageType` to hold writes until the server's ready message.
- Beacon as the viewer (BEAM-155): a Beacon on one computer shows and controls another.
  - Wire: `clientKind` on `hello` and `auth_request` (`beacon-mac`, `beacon-windows`, absent from Beam); `supportsDesktopInput` on `pair_success` and `auth_success`; `media_key.keyEvent` `{usage, down}` (one physical key, USB HID Keyboard/Keypad usage); `pointer.phase` `hover`; `pointer.button` `middle`. All optional and ignorable, pinned by fixture tests. A viewer sends the new input only to a host that set `supportsDesktopInput`. See [wire-format.md](docs/wire-format.md#media_key) and [input.md](docs/input.md#a-desktop-viewer-since-180).
  - `Phoros`: `PairingMessage.clientKind`, `.supportsDesktopInput`; `PeerCapabilities.clientKind`, `.supportsDesktopInput`; `MediaKeyCommand.keyEvent` and `KeyEvent`; `PointerEvent.Phase.hover`, `PointerEvent.knownButton` and `PointerButton`.
  - `PhorosSession`: `HostCapabilities.supportsDesktopInput`, `ClientCapabilities.clientKind`.
  - `PhorosInput`: `HIDKeyboard` (HID usages to and from macOS key codes, modifier flags); `InputReplay.keyEvent(usage:down:)`, `releaseAllKeys()`, `pointerDown(at:button:count:)`, `click(at:button:count:)`, the middle button, and move deltas on pointer moves.
- `hostPlatform` on `pair_success` and `auth_success` (BEAM-76): `windows` from Beacon for Windows, absent from a Mac.
- `phoros-core` builds off Apple platforms with the `rust-crypto` feature (BEAM-150), for Beacon for Windows.
- Source changes: `ControlMessage` has a new case, `.anywhereEnable`, and `PhorosConnectionEnd` has `.pipeClosed(code:reason:)`. A switch over either that lists every case needs one more. `PeerEvent` has `.gathered(candidates:)`. `PointerEvent.Phase` has `.hover`.
- `inputNeedsPermission` on `pair_success` and `auth_success` (`PairingMessage`, `PeerCapabilities`, `HostCapabilities`): the host's OS is dropping input until the person allows it (Accessibility on a Mac). Optional and ignorable.
- Fixes: `PhorosWebSocketPipe` keeps its state on a serial queue of its own, so concurrent sends can't corrupt a frame. A peer with ICE servers sends 1150-byte datagrams (LAN sessions keep 1400), so video gets through TURN and smaller-MTU cellular paths.
- PhorosCore ships with this release: the XCFramework asset of release 1.8.0 (`coreVersion` follows the package version from now on).
- The vendored apple-cryptokit-rs asks Xcode 27's `swift build` for the native build engine, whose library links into the release XCFramework (the Swift Build engine makes its entry points local).

## 1.7.0

Protocol version stays 1. Additive on the wire. One source change for exhaustive switches.

- Encrypted connections (BEAM-104). Before this release the TCP connection was plaintext. It carried the pairing secret, every key press, click and typed character, and the video too after a fallback to TCP. `PhorosConnection` and `PhorosLegacyTransport` now take `security:`. On an encrypted connection the client opens with `secure_hello`. Both sides run X25519 and mix in the pairing secret. Every frame after that is sealed with AES-256-GCM. The session inside is unchanged. The wire is in [wire-format.md](docs/wire-format.md#encrypted-connections) and the threat model in [SECURITY.md](SECURITY.md).
- `PhorosSession`: `SecureChannelClient`, `SecureChannelHost`, `SecureHandshakeMessage`, `FrameCipher` and `SecureChannelError`.
- `PhorosNetwork`: `PhorosConnectionSecurity`; `PhorosConnection.isEncrypted`, `secureDeviceID`, `handshakeTimeout`, and `sendFramed(_:completion:)`, which seals frames that were already length-prefixed. `PhorosLegacyTransport` writes through it. A host given `.host(storedSecret:allowsPlaintext:)` serves an older plaintext client only when `allowsPlaintext` is set.
- `Phoros`: `supportsEncryption` capability (`PairingMessage`, `PeerCapabilities`, `HostCapabilities`).
- Source change: `PhorosConnectionEnd` has a new case, `.secureChannelFailed(SecureChannelError)`. A switch over it that lists every case needs one more.
- Cost: 16 bytes per frame, about 1 µs of AES-GCM per 1.4 KB packet on each side (Apple M4).
- Fix: the quality preset pin test still listed the presets from before 1.6.0.

## 1.6.0

Protocol version stays 1. Additive.

- `Phoros`: `QualityPreset` adds 1440p, 2160p, and display-native 30/60 fps presets. `PairingMessage.maximumVideoDimension` lets a host advertise the selected display's long-edge limit to clients.

## 1.5.0

Protocol version stays 1. Additive.

- `Phoros`: optional `MediaKeyCommand.specialKey` string for named desktop keys. `SpecialKey` names Escape, Tab, the arrows, Home, End, Page Up, Page Down, Forward Delete and F1 to F12. Hosts ignore a value they do not know.
- `Phoros`: `supportsPointer` capability, optional `Click.count` for double- and triple-clicks, and optional `MediaKeyCommand.pointer` (`PointerEvent`: press, drag, release and scroll).
- `PhorosInput`: `InputReplay.typeSpecialKey`, `click(at:right:count:)`, `pointerDown`, `pointerMove`, `pointerUp`, `releasePointer` and `scroll`.
- `PhorosInput`: fix. A chord from `pressKey` left its modifiers set on the event source, so the next plain character typed with them (⌘ stayed held after ⌘C). Chords now press and release real modifier keys, and Unicode characters carry empty flags.

## 1.4.2

Protocol version stays 1. Additive.

- `PhorosCore`, a new product: the Phoros 2 realtime peer. A Rust core (str0m, vendored with a 5 ms NACK interval and no pacer) behind a C ABI, shipped as `PhorosCore.xcframework.zip` on the release and pinned by checksum in `Package.swift`. `RealtimePeer` owns a UDP socket, ICE, DTLS, SCTP and one video stream each way. `PhorosPeerTransport` is a `PhorosRealtimeTransport` over it: video over RTP with RTX and a datagram-level XOR FEC, parameter sets and control on the reliable lane, input on the realtime lane (50 ms lifetime), audio on its own lane (400 ms lifetime, reordered on receipt), frame acks, a stall signal for a host watchdog, a keyframe request when a gap is not repaired in time, and `cancel()` as a full teardown.
- `Phoros`: `ControlMessage.transportOffer` and `.transportAnswer` carry `TransportOffer` (`kind`, `address`, `info`, and `hostMicros`, the host clock so the receiver can put RTP's 32-bit timestamps back on the full timeline). `ControlMessage.transportFallback`: the host moved media and input back to the base transport. `ControllerReport.sequence`, an optional trailing sequence number for a report delivered on more than one transport.
- 136 tests.

## 1.4.1

Protocol version stays 1. Additive.

- `Phoros`: `ControlMessage.bitrateCapRequest(bitsPerSecond:)`, a client's ceiling on the video bitrate; `nil` lifts it. `Equatable`/JSON round trip covered.

## 1.4.0

Protocol version stays 1. Additive.

- `Phoros`: `PairingMessage.maximumFrameRate` (auth_request), the highest frame rate the client wants; `PeerCapabilities.videoFrameRate(preset:hostRefreshRate:)` raises a 60 fps preset toward it. `PairingMessage.supportsClockSync` (auth_success). `ControlMessage.clockProbe` and `.clockReply` with `ClockProbe` and `ClockReply`.
- `PhorosSession`: `BitrateController` sets the video bitrate from the round trip of a control ping on the media connection, the one signal that sees the sender's socket buffer and the access point. `ClockSync` estimates the host's clock offset from probe replies so a client can read a frame's timestamp as an age. `SendScheduler`: `admitCapture` and `shouldEncodeVideo` refuse a frame before it is encoded, `enqueueVideoFrame` sends a frame as one write, queued bytes and `transportBacklog` count toward the budget, `maximumQueueDelay` shrinks the budget to a measured `drainRate`, delta frames are refused while a keyframe is owed and shed by `maximumVideoQueueAge`, `needsKeyframe` asks for recovery. `ControllerSampler` is event driven: `GCController` value changes are sent as they happen, rate limited to `sampleRate`, with a keepalive. `ClientCapabilities.maximumFrameRate`, `HostCapabilities.supportsClockSync`.
- `PhorosSession`: `PhorosRealtimeTransport`, the seam between an application and the wire, with `RealtimeInbound`, `RealtimeMetrics` and `RealtimeTrace`.
- `PhorosNetwork`: `PhorosLegacyTransport`, the v1 TCP wire behind the seam (framing, fragmentation, reassembly, scheduling, shedding, link probe, bitrate control, heartbeats, keep-awake), and `PhorosConnection.parameters()`, the tuned TCP parameters (no delay, interactive video service class) both ends use. `PhorosNetwork` now depends on `PhorosSession`.
- `PhorosMedia`: `VideoEncoderConfiguration.LatencyTuning` (`lowLatencyRateControl`, `maxFrameDelayCount`, `prioritizeSpeed`, `h264Profile`, `burstMultiplier`), `VideoEncoder.setBitrate` for a live change without a restart, `onFrameDropped` and `droppedFrames`, `keyframeInterval` on the configuration.
- Measured on the reference host and its latency harness at 1080p60: button to decoded frame 47/57 ms (p50/p95) before the release, 27.5/32.9 after it at 60 fps, 19.1/25.0 with a 120 fps client; a 12 Mbps link that carried 16 Mbps of content went from 477/1077 ms to 44/62.
- 123 tests.

## 1.3.0

Protocol version stays 1. Additive.

- `PhorosInput`: `GamepadProfile`. `VirtualGamepad` now presents a known controller identity, `.xboxOne` by default or `.dualShock4`, with that controller's descriptor and report layout. macOS's GameController framework adopts the device and every game gets the same mapping. `.generic` remains for raw-HID readers. The Xbox layout was verified through `GCController` on macOS 26: every button and axis lands on its name. The DualShock 4 layout follows the documented USB report and answers the driver's calibration and identity feature reports, but has not been verified on hardware.
- `VirtualGamepad` cancels the activated device before releasing it (IOKit aborted otherwise) and answers feature-report reads.
- 102 tests.

## 1.2.0

Protocol version stays 1. Additive.

- `Phoros`: `KeyModifiers`, the Carbon-valued mask that `MediaKeyCommand.keystrokeModifiers` carries, with `init?(wireName:)` for `ControlButton.modifier` names.
- `PhorosInput`: `InputReplay` (macOS) posts keystrokes, text, media keys and clicks for `ControlMessage.mediaKey`. `FrameMapping` maps frame-normalised taps and rects to the source with letterbox and viewport lock undone.
- README mark.
- 99 tests.

## 1.1.0

Protocol version stays 1. Everything here is additive.

- `Phoros`: `PairingMessage.supportsControllerInput`, sent by hosts that replay `.input` packets. `PeerCapabilities.supportsControllerInput` reads it with the conservative default.
- `PhorosSession`: `HostCapabilities.supportsControllerInput`.
- `PhorosInput`, new product: `ControllerSampler` and `ReportThrottle` for the client, `VirtualGamepad` (macOS 13+, `IOHIDUserDevice`) for the host, `GamepadReport` for the HID descriptor and report bytes, and `ControllerReport.init(GCExtendedGamepad)`.
- 93 tests.

## 1.0.0

First release. Protocol version 1: the wire contract that Beam 3.0 and Beacon 1.4 speak.

- `Phoros`: packet framing (`PacketHeader`, `Packet`, `LengthPrefix`, `FrameDecoder`), media headers (`VideoFragmentHeader`, `AudioChunkHeader`), codecs (`AudioCodecID`, `VideoCodecID`, `QualityPreset`), `ControllerReport`, handshake (`PairingMessage`, `ControlButton`, `PeerCapabilities`), and `ControlMessage` with type-keyed decoding.
- `PhorosSession`: `PairingHost`, `PairingClient`, `HostAuthenticator`, `ClientCapabilities`, `HostCapabilities`, `SharedSecret`, `FrameAssembler`, `AudioSequenceGuard`, `SendScheduler`, `VideoHold`, `RoundTripProbe`, `HeartbeatMonitor`, `QualityLadder`.
- `PhorosNetwork`: `PhorosConnection`.
- `PhorosMedia`: `VideoEncoder`, `VideoFormat`, `AnnexB`, `PCMChunk`, `AACEncoder`, `AACDecoder`.
- 84 tests. Wire fixtures pin every header's bytes and every message's JSON.
