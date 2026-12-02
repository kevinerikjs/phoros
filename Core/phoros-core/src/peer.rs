//! A str0m peer behind the C ABI: ICE (lite on the host), DTLS, SCTP, two data channels
//! (one reliable and ordered, one unordered with a 50 ms lifetime), driven sans-IO by the
//! caller, or with a socket of its own for the ownership benchmark (BEAM-53).

use std::ffi::{c_char, c_void, CStr};
use std::net::{SocketAddr, UdpSocket};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use str0m::channel::{ChannelConfig, ChannelId, Reliability};
use str0m::ice::IceCreds;
use str0m::media::{MediaKind, MediaTime, Mid};
use str0m::net::{DatagramRecv, Protocol, Receive};
use str0m::rtp::Ssrc;
use str0m::bwe::Bitrate;
use str0m::{Candidate, Event, Input, Output, Rtc};

use crate::turn::{self, Gatherer, Incoming, Kind};
use crate::{PHOROS_ERR_BUSY, PHOROS_ERR_INVALID, PHOROS_ERR_NULL, PHOROS_ERR_PANIC, PHOROS_ERR_POISONED, PHOROS_ERR_TOO_LARGE, PHOROS_MAX_DATAGRAM, PHOROS_OK};

pub const PHOROS_PEER_EVENT_CONNECTED: u32 = 10;
pub const PHOROS_PEER_EVENT_CHANNEL_OPEN: u32 = 11;
pub const PHOROS_PEER_EVENT_ICE_STATE: u32 = 12;
pub const PHOROS_PEER_EVENT_DISCONNECTED: u32 = 13;

pub const PHOROS_CHANNEL_RELIABLE: u32 = 0;
pub const PHOROS_CHANNEL_REALTIME: u32 = 1;
/// `on_data` channel for a decoded RTP video frame: 8 bytes of RTP time in microseconds,
/// 1 byte keyframe, 1 byte contiguous (0 = packets were lost before it), then Annex B.
pub const PHOROS_CHANNEL_VIDEO: u32 = 100;
/// `on_event` value: the host's bandwidth estimate in bits per second (TWCC).
pub const PHOROS_PEER_EVENT_BANDWIDTH: u32 = 14;
/// The peer asked for a keyframe (RTCP PLI/FIR). Host only.
pub const PHOROS_PEER_EVENT_KEYFRAME_REQUEST: u32 = 15;
/// Candidate gathering finished (BEAM-154); the value is the number of local candidates.
/// Only with ICE servers set.
pub const PHOROS_PEER_EVENT_GATHERED: u32 = 16;

/// Candidate types in `PhorosIceStats` (0: no pair selected yet).
pub const PHOROS_CANDIDATE_NONE: u32 = 0;
pub const PHOROS_CANDIDATE_HOST: u32 = 1;
pub const PHOROS_CANDIDATE_SRFLX: u32 = 2;
pub const PHOROS_CANDIDATE_PRFLX: u32 = 3;
pub const PHOROS_CANDIDATE_RELAY: u32 = 4;

/// The path ICE picked and what went through TURN (BEAM-154).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PhorosIceStats {
    /// `PHOROS_CANDIDATE_*` of the selected pair's local candidate.
    pub local_type: u32,
    /// `PHOROS_CANDIDATE_*` of the selected pair's remote candidate.
    pub remote_type: u32,
    /// Wire bytes this peer sent through its own TURN allocation.
    pub relayed_bytes_sent: u64,
    /// Bytes this peer sent directly to the other side's relay candidate (their TURN carries them).
    pub remote_relay_bytes_sent: u64,
    /// Bytes this peer sent on the selected pair while either end of it is a relay candidate:
    /// what TURN carried, and what Cloudflare bills, for this peer's direction. Wire bytes
    /// (with TURN framing) when the relay is ours. The number to report as usage.
    pub relayed_bytes: u64,
}

pub const PHOROS_CODEC_H264: u32 = 0;
pub const PHOROS_CODEC_H265: u32 = 1;
const VIDEO_SSRC: u32 = 0x5048_4F52;
const VIDEO_RTX_SSRC: u32 = 0x5048_4F53;
const PT_H264: u8 = 96;
const PT_H264_RTX: u8 = 97;
const PT_H265: u8 = 98;
const PT_H265_RTX: u8 = 99;

/// Called for every message received on a data channel. `channel` is 0 (reliable) or 1
/// (realtime). The bytes are valid for the duration of the call.
pub type PhorosDataCallback = Option<unsafe extern "C" fn(user: *mut c_void, channel: u32, bytes: *const u8, len: usize)>;
pub type PhorosEventCallback = crate::PhorosEventCallback;

struct Inner {
    rtc: Rtc,
    user: *mut c_void,
    on_event: PhorosEventCallback,
    on_data: PhorosDataCallback,
    is_host: bool,
    local_addr: SocketAddr,
    remote_addr: Option<SocketAddr>,
    base_instant: Instant,
    base_us: Option<i64>,
    channels: Vec<ChannelId>,
    outbox: Vec<u8>,
    outbox_to: Option<SocketAddr>,
    connected: bool,
    /// When str0m last asked to be polled again.
    next_timeout: Option<Instant>,
    /// TWCC has produced an estimate at least once.
    bwe_reported: bool,
    /// Where str0m sends the transmit in `outbox` from: the host address, or the relay.
    outbox_from: Option<SocketAddr>,
    /// ICE servers for the own socket (BEAM-154). Empty: host candidate only, as before.
    ice_servers: Vec<turn::ServerUrl>,
    /// Gathering and the TURN client, while the own socket runs with ICE servers.
    gatherer: Option<Gatherer>,
    /// Remote candidates as signalled: the bootstrap address plus the `candidates` list.
    remote_candidates: Vec<(Kind, SocketAddr)>,
    /// (from, to) of the last DTLS/SRTP datagram: the pair ICE nominated.
    selected: Option<(SocketAddr, SocketAddr)>,
    remote_relay_bytes_sent: u64,
    /// Bytes sent on the selected pair while either end of it is a relay candidate.
    relayed_bytes: u64,
    /// `runOwnSocket` was called; ICE servers can no longer change.
    running: bool,
    /// PHOROS_ICE_TRACE: print each check and each change of the pair in use to stderr.
    ice_trace: bool,
}
unsafe impl Send for Inner {}

impl Inner {
    /// `next_timeout` on the caller's clock, in microseconds.
    fn next_timeout_us(&self, now_us: i64) -> i64 {
        match self.next_timeout {
            Some(at) => {
                let from_now = at.saturating_duration_since(self.base_instant + Duration::from_micros(now_us.saturating_sub(self.base_us.unwrap_or(now_us)).max(0) as u64));
                now_us + from_now.as_micros() as i64
            }
            None => now_us + 5_000,
        }
    }
}

pub struct PhorosPeer {
    inner: Arc<Mutex<Inner>>,
    /// Design B: the core owns the socket and a thread.
    socket_thread: Mutex<Option<JoinHandle<()>>>,
    stop: Arc<AtomicBool>,
    /// Design B: a send from another thread pokes the loop out of `recv_from` with one
    /// byte to its own socket, so a transmit never waits for the read timeout.
    poke: Mutex<Option<(UdpSocket, SocketAddr)>>,
    /// Harness stats: when the last send was called (micros since `stats_base`), the delay
    /// send -> datagram on the wire for the last send and the worst one, and the socket's
    /// service class (0 best effort, 3 video, 4 voice), applied at bind.
    stats_base: Instant,
    last_send_us: Arc<std::sync::atomic::AtomicI64>,
    wire_delay_last_us: Arc<std::sync::atomic::AtomicI64>,
    wire_delay_max_us: Arc<std::sync::atomic::AtomicI64>,
    /// When the last datagram was read off the socket (micros since `stats_base`).
    last_recv_us: Arc<std::sync::atomic::AtomicI64>,
    service_class: std::sync::atomic::AtomicI32,
    /// Set when candidate gathering has finished (at once without ICE servers).
    gathered: Arc<(Mutex<bool>, Condvar)>,
}

impl Inner {
    fn instant(&mut self, now_us: i64) -> Instant {
        let base = *self.base_us.get_or_insert(now_us);
        self.base_instant + Duration::from_micros(now_us.saturating_sub(base).max(0) as u64)
    }

    /// Runs the state machine until it asks for a timeout or has something to send.
    /// Returns true when a transmit is waiting in `outbox`. Events are queued in `pending`
    /// and dispatched by the caller after the lock is released: a callback that calls back
    /// into the peer (an echo, a reply) must not deadlock.
    fn pump(&mut self, pending: &mut Vec<Pending>) -> Result<bool, i32> {
        loop {
            match self.rtc.poll_output().map_err(|_| PHOROS_ERR_PANIC)? {
                Output::Timeout(at) => { self.next_timeout = Some(at); return Ok(false) }
                Output::Transmit(t) => {
                    self.outbox.clear();
                    self.outbox.extend_from_slice(&t.contents);
                    self.outbox_to = Some(t.destination);
                    self.outbox_from = Some(t.source);
                    return Ok(true);
                }
                Output::Event(event) => self.handle(event, pending),
            }
        }
    }

    fn handle(&mut self, event: Event, pending: &mut Vec<Pending>) {
        match event {
            Event::Connected => {
                self.connected = true;
                pending.push(Pending::Event(PHOROS_PEER_EVENT_CONNECTED, 0));
            }
            Event::IceConnectionStateChange(state) => pending.push(Pending::Event(PHOROS_PEER_EVENT_ICE_STATE, state as i64)),
            Event::ChannelOpen(id, _label) => {
                if !self.channels.contains(&id) { self.channels.push(id); }
                let index = self.channels.iter().position(|c| *c == id).unwrap_or(0);
                pending.push(Pending::Event(PHOROS_PEER_EVENT_CHANNEL_OPEN, index as i64));
            }
            Event::ChannelData(data) => {
                let index = self.channels.iter().position(|c| *c == data.id).unwrap_or(0) as u32;
                pending.push(Pending::Data(index, data.data));
            }
            Event::MediaData(media) => {
                // A frame after a gap that NACK/RTX did not close: the decoder's reference
                // chain is broken, so ask the sender for a keyframe with RTCP PLI. The host
                // sees Event::KeyframeRequest and encodes one.
                if !media.contiguous {
                    if let Some(rx) = self.rtc.direct_api().stream_rx_by_mid(media.mid, None) {
                        rx.request_keyframe(str0m::media::KeyframeRequestKind::Pli);
                    }
                }
                let keyframe = match media.codec_extra {
                    str0m::format::CodecExtra::H264(e) => e.is_keyframe,
                    str0m::format::CodecExtra::H265(e) => e.is_keyframe,
                    _ => false,
                };
                let micros = (media.time.as_seconds() * 1_000_000.0) as i64;
                let mut buf = Vec::with_capacity(10 + media.data.len());
                buf.extend_from_slice(&micros.to_le_bytes());
                buf.push(keyframe as u8);
                buf.push(media.contiguous as u8);
                buf.extend_from_slice(&media.data);
                pending.push(Pending::Data(PHOROS_CHANNEL_VIDEO, buf));
            }
            Event::KeyframeRequest(_) => pending.push(Pending::Event(PHOROS_PEER_EVENT_KEYFRAME_REQUEST, 0)),
            Event::EgressBitrateEstimate(kind) => {
                self.bwe_reported = true;
                let bps = match kind { str0m::bwe::BweKind::Twcc(b) => b.as_u64(), str0m::bwe::BweKind::Remb(_, b) => b.as_u64(), _ => return };
                pending.push(Pending::Event(PHOROS_PEER_EVENT_BANDWIDTH, bps as i64));
            }
            _ => {}
        }
    }

    fn callbacks(&self) -> (PhorosEventCallback, PhorosDataCallback, *mut c_void) {
        (self.on_event, self.on_data, self.user)
    }
}

enum Pending {
    Event(u32, i64),
    Data(u32, Vec<u8>),
}

/// Dispatches queued events with no lock held.
unsafe fn dispatch(pending: Vec<Pending>, on_event: PhorosEventCallback, on_data: PhorosDataCallback, user: *mut c_void) {
    for p in pending {
        match p {
            Pending::Event(kind, value) => { if let Some(cb) = on_event { cb(user, kind, value) } }
            Pending::Data(channel, data) => { if let Some(cb) = on_data { cb(user, channel, data.as_ptr(), data.len()) } }
        }
    }
}

fn guard<T>(f: impl FnOnce() -> Result<T, i32>) -> Result<T, i32> {
    match catch_unwind(AssertUnwindSafe(f)) { Ok(r) => r, Err(_) => Err(PHOROS_ERR_PANIC) }
}

unsafe fn cstr(p: *const c_char) -> Option<String> {
    if p.is_null() { return None; }
    CStr::from_ptr(p).to_str().ok().map(|s| s.to_string())
}

#[cfg(not(any(target_vendor = "apple", feature = "rust-crypto")))]
compile_error!("phoros-core needs CryptoKit (Apple platforms) or the `rust-crypto` feature (BEAM-150)");

/// DTLS/SRTP crypto for a new peer (BEAM-150): CryptoKit on Apple platforms, pure Rust
/// elsewhere. With `rust-crypto` on an Apple platform, `PHOROS_CRYPTO=rust` picks Rust for
/// this peer, so one process can test a Windows-style host against an iPhone-style client.
fn crypto_provider() -> str0m::crypto::CryptoProvider {
    #[cfg(all(target_vendor = "apple", feature = "rust-crypto"))]
    if std::env::var("PHOROS_CRYPTO").as_deref() == Ok("rust") {
        return str0m_rust_crypto::default_provider();
    }
    #[cfg(target_vendor = "apple")]
    { str0m_apple_crypto::default_provider() }
    #[cfg(not(target_vendor = "apple"))]
    { str0m_rust_crypto::default_provider() }
}

/// Datagram target for a session on one network: str0m's 1150 is sized for the public
/// internet; on a LAN 1400 fits a 1500 MTU and sends ~18% fewer packets for the same
/// bitrate, which is what the phone's Wi-Fi taxes. PHOROS_MTU overrides.
fn lan_mtu() -> usize {
    std::env::var("PHOROS_MTU").ok().and_then(|v| v.parse().ok()).unwrap_or(1400)
}

/// Datagram target once ICE servers are set (Beam Anywhere, BEAM-154): the path may be a TURN
/// relay (ChannelData or a Send indication wraps every datagram) or a cellular or tunnelled
/// link with a smaller MTU, where 1400-byte video datagrams were dropped while small audio
/// ones got through. 1150 is str0m's internet default. PHOROS_MTU still overrides.
fn internet_mtu() -> usize {
    std::env::var("PHOROS_MTU").ok().and_then(|v| v.parse().ok()).unwrap_or(1150)
}

fn new_rtc(is_host: bool, addr: SocketAddr, mtu: usize) -> Result<Rtc, i32> {
    let provider = Arc::new(crypto_provider());
    // NACKs go out as soon as a gap is seen (str0m's default waits up to 33 ms); the
    // interval is a phoros patch on the vendored crate. PHOROS_NACK_MS overrides.
    let nack_ms: u64 = std::env::var("PHOROS_NACK_MS").ok().and_then(|v| v.parse().ok()).unwrap_or(5);
    // The receive buffer waits this many frames for a repair before it gives up on a gap
    // (str0m's default is 30, 300 ms at 100 fps). Six frames leave room for several NACK
    // rounds on Wi-Fi and bound the stall; the PLI then fetches a keyframe.
    let hold_back: usize = std::env::var("PHOROS_HOLD_FRAMES").ok().and_then(|v| v.parse().ok()).unwrap_or(6);
    // Datagram target: `mtu` (lan_mtu or internet_mtu).
    let mut builder = Rtc::builder()
        .set_crypto_provider(provider)
        .set_mtu(mtu..=1500)
        .set_nack_min_interval(Duration::from_millis(nack_ms))
        .set_reordering_size_video(hold_back)
        .set_ice_lite(is_host)
        .set_local_ice_credentials(IceCreds::new())
        .clear_codecs();
    // H.264 (packetization mode 1, high profile) and H.265, each with an RTX stream, so
    // str0m packetizes the Annex B frames the encoder produces and can resend on NACK.
    // PHOROS_NO_RTX=1: no retransmission stream (experiment); a lost packet is then a gap.
    let no_rtx = std::env::var("PHOROS_NO_RTX").map(|v| v == "1").unwrap_or(false);
    builder.codec_config().add_h264(PT_H264.into(), if no_rtx { None } else { Some(PT_H264_RTX.into()) }, true, 0x64_00_1f);
    builder.codec_config().add_h265(PT_H265.into(), if no_rtx { None } else { Some(PT_H265_RTX.into()) }, 1, 0, 120);
    // The bandwidth estimator is on: its estimate drives the encoder through the
    // BANDWIDTH event. Its pacer is neutered in the vendored str0m (packets leave as
    // they exist); paced at the estimate it held frames for hundreds of ms.
    // PHOROS_BWE=0 turns the estimator off for experiments.
    let bwe = std::env::var("PHOROS_BWE").map(|v| v != "0").unwrap_or(true);
    if is_host && bwe { builder = builder.enable_bwe(Some(Bitrate::kbps(4_000))); }
    let mut rtc = builder.build(Instant::now());
    rtc.direct_api().set_ice_controlling(!is_host);
    let candidate = Candidate::host(addr, Protocol::Udp).map_err(|_| PHOROS_ERR_NULL)?;
    rtc.add_local_candidate(candidate);
    Ok(rtc)
}

/// Creates a peer bound (logically) to `local_addr` ("ip:port"). A host runs ICE lite and
/// answers DTLS; a client controls ICE and starts DTLS. `owns_socket` = design B: the core
/// binds the address itself and runs its own thread; feed and poll are then not used.
#[no_mangle]
pub unsafe extern "C" fn phoros_peer_create(
    user: *mut c_void, on_event: PhorosEventCallback, on_data: PhorosDataCallback,
    is_host: bool, local_addr: *const c_char,
) -> *mut PhorosPeer {
    let Some(addr) = cstr(local_addr).and_then(|s| s.parse::<SocketAddr>().ok()) else { return std::ptr::null_mut() };
    let built = guard(|| new_rtc(is_host, addr, lan_mtu()));
    let Ok(rtc) = built else { return std::ptr::null_mut() };
    let peer = Box::new(PhorosPeer {
        inner: Arc::new(Mutex::new(Inner {
            rtc, user, on_event, on_data, is_host, local_addr: addr, remote_addr: None,
            base_instant: Instant::now(), base_us: None, channels: Vec::new(),
            outbox: Vec::with_capacity(2048), outbox_to: None, connected: false, next_timeout: None, bwe_reported: false,
            outbox_from: None, ice_servers: Vec::new(), gatherer: None, remote_candidates: Vec::new(), selected: None,
            remote_relay_bytes_sent: 0, relayed_bytes: 0, running: false, ice_trace: false,
        })),
        socket_thread: Mutex::new(None),
        stop: Arc::new(AtomicBool::new(false)),
        poke: Mutex::new(None),
        stats_base: Instant::now(),
        last_send_us: Arc::new(std::sync::atomic::AtomicI64::new(-1)),
        wire_delay_last_us: Arc::new(std::sync::atomic::AtomicI64::new(0)),
        wire_delay_max_us: Arc::new(std::sync::atomic::AtomicI64::new(0)),
        last_recv_us: Arc::new(std::sync::atomic::AtomicI64::new(-1)),
        service_class: std::sync::atomic::AtomicI32::new(3),
        gathered: Arc::new((Mutex::new(true), Condvar::new())),
    });
    Box::into_raw(peer)
}

#[no_mangle]
pub unsafe extern "C" fn phoros_peer_destroy(peer: *mut PhorosPeer) {
    if peer.is_null() { return; }
    let peer = Box::from_raw(peer);
    peer.stop.store(true, Ordering::SeqCst);
    if let Ok(mut t) = peer.socket_thread.lock() {
        if let Some(handle) = t.take() { let _ = handle.join(); }
    }
    drop(peer);
}

/// Writes "ufrag\npass\nfingerprint-hex" into `out`, NUL terminated. Returns the length
/// needed, or an error status. What the bootstrap carries to the other side.
#[no_mangle]
pub unsafe extern "C" fn phoros_peer_local_info(peer: *mut PhorosPeer, out: *mut c_char, capacity: usize) -> i32 {
    if peer.is_null() || out.is_null() { return PHOROS_ERR_NULL; }
    let peer = &*peer;
    match guard(|| {
        let mut inner = peer.inner.lock().map_err(|_| PHOROS_ERR_POISONED)?;
        let creds = inner.rtc.direct_api().local_ice_credentials();
        let fp = inner.rtc.direct_api().local_dtls_fingerprint().clone();
        let hex: String = fp.bytes.iter().map(|b| format!("{:02x}", b)).collect();
        let text = format!("{}\n{}\n{}", creds.ufrag, creds.pass, hex);
        let bytes = text.as_bytes();
        if bytes.len() + 1 > capacity { return Err(PHOROS_ERR_TOO_LARGE); }
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), out as *mut u8, bytes.len());
        *out.add(bytes.len()) = 0;
        Ok(bytes.len() as i32)
    }) { Ok(n) => n, Err(e) => e }
}

/// The other side's info, from the bootstrap, and its address. Starts ICE, DTLS and SCTP.
#[no_mangle]
pub unsafe extern "C" fn phoros_peer_set_remote(peer: *mut PhorosPeer, info: *const c_char, remote_addr: *const c_char, now_us: i64) -> i32 {
    if peer.is_null() { return PHOROS_ERR_NULL; }
    let (Some(info), Some(addr)) = (cstr(info), cstr(remote_addr).and_then(|s| s.parse::<SocketAddr>().ok())) else { return PHOROS_ERR_NULL };
    let peer = &*peer;
    match guard(|| {
        let mut inner = peer.inner.lock().map_err(|_| PHOROS_ERR_POISONED)?;
        let mut lines = info.split('\n');
        let (ufrag, pass, hex) = (lines.next().unwrap_or("").to_string(), lines.next().unwrap_or("").to_string(), lines.next().unwrap_or("").to_string());
        let bytes: Vec<u8> = (0..hex.len() / 2).filter_map(|i| u8::from_str_radix(&hex[i * 2..i * 2 + 2], 16).ok()).collect();
        let is_host = inner.is_host;
        inner.remote_addr = Some(addr);
        {
            let mut api = inner.rtc.direct_api();
            api.set_remote_ice_credentials(IceCreds { ufrag, pass });
            api.set_remote_fingerprint(str0m::config::Fingerprint { hash_func: "sha-256".into(), bytes });
            api.start_dtls(!is_host).map_err(|_| PHOROS_ERR_PANIC)?;
            api.start_sctp(!is_host);
            // Three pre-negotiated channels, the same ids on both sides. Realtime carries video
            // deltas and input, where a message older than 50 ms is worthless. Audio gets its
            // own lane with a longer lifetime: the receiver buffers a few hundred ms of it, so
            // a chunk held up by a radio stall is still worth delivering (dropping it is a hole
            // in the sound), and audio must never queue behind a keyframe on the reliable lane.
            let reliable = api.create_data_channel(ChannelConfig { label: "reliable".into(), ordered: true, reliability: Reliability::Reliable, negotiated: Some(0), protocol: String::new() });
            let realtime = api.create_data_channel(ChannelConfig { label: "realtime".into(), ordered: false, reliability: Reliability::MaxPacketLifetime { lifetime: 50 }, negotiated: Some(1), protocol: String::new() });
            let audio = api.create_data_channel(ChannelConfig { label: "audio".into(), ordered: false, reliability: Reliability::MaxPacketLifetime { lifetime: 400 }, negotiated: Some(2), protocol: String::new() });
            inner.channels = vec![reliable, realtime, audio];
        }
        // One video media line, one stream each way, fixed SSRCs both sides know.
        let mid: Mid = "0".into();
        inner.rtc.direct_api().declare_media(mid, MediaKind::Video);
        if is_host {
            inner.rtc.direct_api().declare_stream_tx(Ssrc::from(VIDEO_SSRC), Some(Ssrc::from(VIDEO_RTX_SSRC)), mid, None);
        } else {
            inner.rtc.direct_api().expect_stream_rx(Ssrc::from(VIDEO_SSRC), Some(Ssrc::from(VIDEO_RTX_SSRC)), mid, None);
            inner.rtc.direct_api().enable_twcc_feedback();
        }
        let candidate = Candidate::host(addr, Protocol::Udp).map_err(|_| PHOROS_ERR_NULL)?;
        inner.rtc.add_remote_candidate(candidate);
        inner.remote_candidates.push((Kind::Host, addr));
        if let Some(g) = inner.gatherer.as_mut() { g.add_remote_ip(addr.ip(), Instant::now()); }
        let at = inner.instant(now_us);
        inner.rtc.handle_input(Input::Timeout(at)).map_err(|_| PHOROS_ERR_PANIC)?;
        Ok(())
    }) { Ok(()) => PHOROS_OK, Err(e) => e }
}

/// A datagram arrived from `source` ("ip:port"). Design A only.
#[no_mangle]
pub unsafe extern "C" fn phoros_peer_feed(peer: *mut PhorosPeer, bytes: *const u8, len: usize, source: *const c_char, now_us: i64) -> i32 {
    if peer.is_null() || bytes.is_null() { return PHOROS_ERR_NULL; }
    if len > PHOROS_MAX_DATAGRAM { return PHOROS_ERR_TOO_LARGE; }
    let peer = &*peer;
    let source = cstr(source).and_then(|s| s.parse::<SocketAddr>().ok());
    match guard(|| {
        let mut inner = peer.inner.lock().map_err(|_| PHOROS_ERR_POISONED)?;
        let source = source.or(inner.remote_addr).ok_or(PHOROS_ERR_NULL)?;
        let slice = std::slice::from_raw_parts(bytes, len);
        let at = inner.instant(now_us);
        let contents = DatagramRecv::try_from(slice).map_err(|_| PHOROS_ERR_TOO_LARGE)?;
        let destination = inner.local_addr;
        inner.rtc.handle_input(Input::Receive(at, Receive { proto: Protocol::Udp, source, destination, contents })).map_err(|_| PHOROS_ERR_PANIC)?;
        Ok(())
    }) { Ok(()) => PHOROS_OK, Err(e) => e }
}

/// Runs the state machine at `now_us`. Fills `out` like `phoros_core_poll`: a transmit (to
/// the remote address) or a timeout. Call until it returns a timeout. Design A only.
#[no_mangle]
pub unsafe extern "C" fn phoros_peer_poll(peer: *mut PhorosPeer, now_us: i64, out: *mut crate::PhorosPoll) -> i32 {
    if peer.is_null() || out.is_null() { return PHOROS_ERR_NULL; }
    let peer = &*peer;
    match guard(|| {
        let mut pending = Vec::new();
        let (on_event, on_data, user);
        {
            let mut inner = peer.inner.lock().map_err(|_| PHOROS_ERR_POISONED)?;
            let at = inner.instant(now_us);
            inner.rtc.handle_input(Input::Timeout(at)).map_err(|_| PHOROS_ERR_PANIC)?;
            if inner.pump(&mut pending)? {
                (*out).kind = crate::PhorosPollKind::Transmit;
                (*out).buffer = inner.outbox.as_ptr();
                (*out).len = inner.outbox.len();
                (*out).at_us = now_us;
            } else {
                (*out).kind = crate::PhorosPollKind::Timeout;
                (*out).buffer = std::ptr::null();
                (*out).len = 0;
                (*out).at_us = inner.next_timeout_us(now_us);
            }
            (on_event, on_data, user) = inner.callbacks();
        }
        dispatch(pending, on_event, on_data, user);
        Ok(())
    }) { Ok(()) => PHOROS_OK, Err(e) => e }
}

/// Sends `bytes` on channel 0 (reliable), 1 (realtime) or 2 (audio). Returns an error before
/// the channel is open.
#[no_mangle]
pub unsafe extern "C" fn phoros_peer_send(peer: *mut PhorosPeer, channel: u32, bytes: *const u8, len: usize) -> i32 {
    if peer.is_null() || bytes.is_null() { return PHOROS_ERR_NULL; }
    let peer = &*peer;
    match guard(|| {
        let mut inner = peer.inner.lock().map_err(|_| PHOROS_ERR_POISONED)?;
        let id = *inner.channels.get(channel as usize).ok_or(PHOROS_ERR_NULL)?;
        let slice = std::slice::from_raw_parts(bytes, len);
        let mut ch = inner.rtc.channel(id).ok_or(PHOROS_ERR_NULL)?;
        // false: the association's send buffer (128 KB across streams) cannot take it now.
        // The caller queues and retries; the core never buffers beyond what SCTP will.
        if !ch.write(true, slice).map_err(|_| PHOROS_ERR_PANIC)? { return Err(PHOROS_ERR_BUSY); }
        drop(inner);
        peer.last_send_us.store(peer.stats_base.elapsed().as_micros() as i64, Ordering::Relaxed);
        if let Ok(p) = peer.poke.lock() {
            if let Some((sock, to)) = p.as_ref() { let _ = sock.send_to(&[0u8], to); }
        }
        Ok(())
    }) { Ok(()) => PHOROS_OK, Err(e) => e }
}

/// One encoded video frame, Annex B, at `pts_us` on the media clock. str0m packetizes it
/// (FU-A for H.264, FU for H.265) and pacing, NACK and TWCC apply. Host only.
#[no_mangle]
pub unsafe extern "C" fn phoros_peer_send_video(peer: *mut PhorosPeer, bytes: *const u8, len: usize, pts_us: i64, codec: u32, is_keyframe: bool) -> i32 {
    if peer.is_null() || bytes.is_null() { return PHOROS_ERR_NULL; }
    let peer = &*peer;
    match guard(|| {
        let mut inner = peer.inner.lock().map_err(|_| PHOROS_ERR_POISONED)?;
        let slice = std::slice::from_raw_parts(bytes, len);
        let pt = if codec == PHOROS_CODEC_H265 { PT_H265 } else { PT_H264 };
        let mid: Mid = "0".into();
        let rtp_time = MediaTime::from_90khz((pts_us.max(0) as u64) * 9 / 100);
        let wallclock = inner.base_instant + Duration::from_micros(pts_us.max(0) as u64);
        let _ = is_keyframe;
        let writer = inner.rtc.writer(mid).ok_or(PHOROS_ERR_NULL)?;
        writer.write(pt.into(), wallclock, rtp_time, slice).map_err(|_| PHOROS_ERR_BUSY)?;
        drop(inner);
        if let Ok(p) = peer.poke.lock() {
            if let Some((sock, to)) = p.as_ref() { let _ = sock.send_to(&[0u8], to); }
        }
        Ok(())
    }) { Ok(()) => PHOROS_OK, Err(e) => e }
}

/// Asks the host's bandwidth estimator to aim for this bitrate; what it reports through
/// PHOROS_PEER_EVENT_BANDWIDTH is what the link allows. Host only.
#[no_mangle]
pub unsafe extern "C" fn phoros_peer_set_desired_bitrate(peer: *mut PhorosPeer, bits_per_second: u64) -> i32 {
    if peer.is_null() { return PHOROS_ERR_NULL; }
    let peer = &*peer;
    match guard(|| {
        let mut inner = peer.inner.lock().map_err(|_| PHOROS_ERR_POISONED)?;
        inner.rtc.bwe().set_desired_bitrate(Bitrate::bps(bits_per_second));
        // Until TWCC has reported once the estimate is str0m's 4 Mbps default, and the pacer
        // drains a 1080p keyframe at that rate. Start from what the preset asks for.
        if !inner.bwe_reported { inner.rtc.bwe().reset(Bitrate::bps(bits_per_second)); }
        Ok(())
    }) { Ok(()) => PHOROS_OK, Err(e) => e }
}

/// Design B: the core binds `local_addr` itself and runs the loop on its own thread until
/// destroy. Callbacks then arrive on that thread. With ICE servers set, the same socket also
/// gathers server-reflexive and relay candidates and carries the TURN traffic (BEAM-154).
#[no_mangle]
pub unsafe extern "C" fn phoros_peer_run_own_socket(peer: *mut PhorosPeer) -> i32 {
    if peer.is_null() { return PHOROS_ERR_NULL; }
    let peer = &*peer;
    let inner = Arc::clone(&peer.inner);
    let stop = Arc::clone(&peer.stop);
    let local = match inner.lock() { Ok(i) => i.local_addr, Err(_) => return PHOROS_ERR_POISONED };
    let socket = match UdpSocket::bind(local) { Ok(s) => s, Err(_) => return PHOROS_ERR_NULL };
    let _ = socket.set_read_timeout(Some(Duration::from_millis(2)));
    set_service_class(&socket, peer.service_class.load(Ordering::Relaxed));
    let (last_send_us, wire_delay_last, wire_delay_max, stats_base, last_recv_us) =
        (Arc::clone(&peer.last_send_us), Arc::clone(&peer.wire_delay_last_us), Arc::clone(&peer.wire_delay_max_us), peer.stats_base, Arc::clone(&peer.last_recv_us));
    let poke_addr = match UdpSocket::bind((local.ip(), 0)) {
        Ok(p) => { let a = p.local_addr().ok(); if let Ok(mut slot) = peer.poke.lock() { *slot = a.map(|_| (p, local)); } a }
        Err(_) => None,
    };
    // ICE servers: start gathering now. Without them nothing below changes behaviour.
    let gathered = Arc::clone(&peer.gathered);
    match inner.lock() {
        Ok(mut i) => {
            i.running = true;
            if !i.ice_servers.is_empty() {
                // PHOROS_ICE_POLICY=relay: only the relay candidate is used (WebRTC's
                // iceTransportPolicy "relay"), for testing the TURN path on one machine.
                let relay_only = std::env::var("PHOROS_ICE_POLICY").map(|v| v == "relay").unwrap_or(false);
                let provider = sha1_hmac_provider();
                let hmac: Arc<dyn Fn(&[u8], &[&[u8]]) -> [u8; 20] + Send + Sync> = Arc::new(move |k: &[u8], d: &[&[u8]]| provider.sha1_hmac(k, d));
                let mut g = Gatherer::start(i.ice_servers.clone(), local, relay_only, hmac, Instant::now());
                let ips: Vec<std::net::IpAddr> = i.remote_candidates.iter().map(|(_, a)| a.ip()).collect();
                for ip in ips { g.add_remote_ip(ip, Instant::now()); }
                i.gatherer = Some(g);
                i.ice_trace = std::env::var("PHOROS_ICE_TRACE").is_ok();
                if let Ok(mut done) = gathered.0.lock() { *done = false; }
            }
        }
        Err(_) => return PHOROS_ERR_POISONED,
    }
    let handle = std::thread::Builder::new().name("phoros-peer".into()).spawn(move || {
        raise_thread_priority();
        let mut buf = vec![0u8; 2000];
        let start = Instant::now();
        let drop_percent: u32 = std::env::var("PHOROS_DROP").ok().and_then(|v| v.parse().ok()).unwrap_or(0);
        let mut drop_seed: u32 = 7;
        // PHOROS_SPREAD_US=<micros>: an experiment switch, a pause after each media-sized
        // datagram so a frame's packets go out spaced instead of as one burst.
        let spread_us: u64 = std::env::var("PHOROS_SPREAD_US").ok().and_then(|v| v.parse().ok()).unwrap_or(0);
        // PHOROS_DELAY_US=<micros>: an experiment switch, every datagram leaves that much
        // later (one-way delay emulation on loopback, so NACK and FEC pay a real round trip).
        let delay_us: u64 = std::env::var("PHOROS_DELAY_US").ok().and_then(|v| v.parse().ok()).unwrap_or(0);
        let mut delayed: std::collections::VecDeque<(Instant, Vec<u8>, SocketAddr)> = std::collections::VecDeque::new();
        // PHOROS_FEC=<k>: after every k media datagrams a repair datagram carrying their XOR
        // (datagram-level, protocol-agnostic: the receiver rebuilds one lost datagram of the
        // group without a round trip and feeds it to the state machine as if it had arrived).
        let fec_k: usize = std::env::var("PHOROS_FEC").ok().and_then(|v| v.parse().ok()).unwrap_or(8);
        let mut fec = FecEncoder::new(fec_k);
        let mut fec_rx = FecDecoder::new();
        // PHOROS_STOP_AFTER_MS=<ms>: a harness switch, the socket loop stops after that
        // long, simulating an interrupted transport, to exercise the fallback to TCP.
        let die_after: Option<Duration> = std::env::var("PHOROS_STOP_AFTER_MS").ok().and_then(|v| v.parse().ok()).map(Duration::from_millis);
        while !stop.load(Ordering::SeqCst) {
            if let Some(d) = die_after { if start.elapsed() > d { return; } }
            // delayed datagrams whose time has come
            while let Some((at, _, _)) = delayed.front() {
                if *at > Instant::now() { break; }
                let (_, bytes, to) = delayed.pop_front().unwrap();
                let _ = socket.send_to(&bytes, to);
            }
            let mut pending = Vec::new();
            // gathering: requests to the STUN/TURN servers, new candidates for str0m
            {
                let mut inner = match inner.lock() { Ok(i) => i, Err(_) => return };
                if inner.gatherer.is_some() {
                    let now = Instant::now();
                    let g = inner.gatherer.as_mut().unwrap();
                    for (bytes, to) in g.poll(now) { let _ = socket.send_to(&bytes, to); }
                    let fresh = g.take_fresh();
                    let finished = g.take_gathered(now);
                    let count = g.candidates().len();
                    for (kind, addr) in fresh {
                        let c = match kind {
                            Kind::Srflx => Candidate::server_reflexive(addr, local, Protocol::Udp),
                            Kind::Relay => Candidate::relayed(addr, local, Protocol::Udp),
                            _ => continue,
                        };
                        if let Ok(c) = c { inner.rtc.add_local_candidate(c); }
                    }
                    if finished {
                        if let Ok(mut done) = gathered.0.lock() { *done = true; }
                        gathered.1.notify_all();
                        pending.push(Pending::Event(PHOROS_PEER_EVENT_GATHERED, count as i64));
                    }
                }
            }
            // drain outbound, then dispatch what the state machine produced, lock released
            let callbacks;
            loop {
                let mut inner = match inner.lock() { Ok(i) => i, Err(_) => return };
                let now_us = start.elapsed().as_micros() as i64;
                let at = inner.instant(now_us);
                if inner.rtc.handle_input(Input::Timeout(at)).is_err() { return; }
                match inner.pump(&mut pending) {
                    Ok(true) => {
                        // PHOROS_DROP=<percent>: a harness switch, drops that share of the
                        // media-sized datagrams on the floor to exercise NACK and RTX.
                        let dropped = drop_percent > 0 && inner.outbox.len() > 200 && (drop_seed.wrapping_mul(1103515245).wrapping_add(12345) >> 16) % 100 < drop_percent;
                        drop_seed = drop_seed.wrapping_mul(1103515245).wrapping_add(12345);
                        if let Some(to) = inner.outbox_to {
                            let mut out: Vec<(Vec<u8>, SocketAddr)> = Vec::with_capacity(2);
                            if !dropped { out.push((inner.outbox.clone(), to)); }
                            if fec_k > 0 && inner.outbox.len() > 200 {
                                if let Some(repair) = fec.push(&inner.outbox) { out.push((repair, to)); }
                            }
                            if inner.gatherer.is_some() { out = inner.route(out); }
                            for (bytes, to) in out {
                                if delay_us > 0 { delayed.push_back((Instant::now() + Duration::from_micros(delay_us), bytes, to)); }
                                else { let _ = socket.send_to(&bytes, to); }
                            }
                        }
                        let sent_at = last_send_us.swap(-1, Ordering::Relaxed);
                        if sent_at >= 0 {
                            let d = stats_base.elapsed().as_micros() as i64 - sent_at;
                            wire_delay_last.store(d, Ordering::Relaxed);
                            wire_delay_max.fetch_max(d, Ordering::Relaxed);
                        }
                        let media_sized = inner.outbox.len() > 200;
                        drop(inner);
                        if spread_us > 0 && media_sized { std::thread::sleep(Duration::from_micros(spread_us)); }
                    }
                    Ok(false) => { callbacks = inner.callbacks(); break; }
                    Err(_) => return,
                }
            }
            dispatch(pending, callbacks.0, callbacks.1, callbacks.2);
            // sleep until str0m's next timeout, or a datagram
            {
                let wait = match inner.lock() {
                    Ok(i) => {
                        let mut at = i.next_timeout;
                        if let Some(g) = i.gatherer.as_ref().and_then(|g| g.next_timeout()) { at = Some(at.map_or(g, |a| a.min(g))); }
                        at.map(|at| at.saturating_duration_since(Instant::now())).unwrap_or(Duration::from_millis(5))
                    }
                    Err(_) => return,
                };
                let wait = match delayed.front() { Some((at, _, _)) => wait.min(at.saturating_duration_since(Instant::now())), None => wait };
                let _ = socket.set_read_timeout(Some(wait.max(Duration::from_micros(100)).min(Duration::from_millis(50))));
            }
            match socket.recv_from(&mut buf) {
                Ok((_, from)) if Some(from) == poke_addr => {}   // a poke: loop and drain
                Ok((n, from)) => {
                    last_recv_us.store(stats_base.elapsed().as_micros() as i64, Ordering::Relaxed);
                    let mut inner = match inner.lock() { Ok(i) => i, Err(_) => return };
                    // from a STUN/TURN server: a response for the gatherer, or relayed data
                    // that arrived at the relay address, from the peer it names
                    let mut source = from;
                    let mut destination = inner.local_addr;
                    let mut relayed: Option<Vec<u8>> = None;
                    if let Some(g) = inner.gatherer.as_mut() {
                        if g.is_server(from) {
                            match g.handle_incoming(from, &buf[..n], Instant::now()) {
                                Incoming::Consumed => continue,
                                Incoming::Relayed { peer, relay, data } => { source = peer; destination = relay; relayed = Some(data); }
                                Incoming::NotOurs => {}
                            }
                        }
                    }
                    let data: &[u8] = match &relayed { Some(d) => d, None => &buf[..n] };
                    // a repair datagram, or a media datagram the decoder tracks for repair
                    let mut datagrams: Vec<Vec<u8>> = Vec::with_capacity(2);
                    if FecDecoder::is_repair(data) {
                        if let Some(recovered) = fec_rx.repair(data) { datagrams.push(recovered); }
                    } else {
                        if data.len() > 200 { fec_rx.saw(data); }
                        datagrams.push(data.to_vec());
                    }
                    let now_us = start.elapsed().as_micros() as i64;
                    let at = inner.instant(now_us);
                    for d in datagrams {
                        if let Ok(contents) = DatagramRecv::try_from(&d[..]) {
                            let _ = inner.rtc.handle_input(Input::Receive(at, Receive { proto: Protocol::Udp, source, destination, contents }));
                        }
                    }
                }
                Err(_) => {}
            }
        }
        // on the way out, free the TURN allocation instead of leaving it for its lifetime
        if let Ok(mut i) = inner.lock() {
            if let Some((bytes, to)) = i.gatherer.as_mut().and_then(|g| g.close(Instant::now())) { let _ = socket.send_to(&bytes, to); }
        }
    });
    match handle {
        Ok(h) => { if let Ok(mut t) = peer.socket_thread.lock() { *t = Some(h); } PHOROS_OK }
        Err(_) => PHOROS_ERR_NULL,
    }
}

impl Inner {
    /// With ICE servers: datagrams str0m sends from the relay candidate go to the TURN server
    /// wrapped; under the relay-only policy, anything else is dropped. Also notes the pair in
    /// use, from the first DTLS/SRTP datagram (STUN checks go to every pair).
    fn route(&mut self, out: Vec<(Vec<u8>, SocketAddr)>) -> Vec<(Vec<u8>, SocketAddr)> {
        let Some(g) = self.gatherer.as_mut() else { return out };
        let from = self.outbox_from;
        let relay = g.relay();
        let now = Instant::now();
        let mut routed = Vec::with_capacity(out.len());
        for (bytes, to) in out {
            let is_stun = bytes.first().is_some_and(|b| *b < 4);
            let to_remote_relay = self.remote_candidates.iter().any(|(k, a)| *k == Kind::Relay && *a == to);
            let via_own_relay = from.is_some() && from == relay;
            let wire = if via_own_relay {
                let Some(w) = g.wrap(to, &bytes, now) else { continue };
                let n = w.0.len();
                routed.push(w);
                n
            } else if g.relay_only() {
                continue;
            } else {
                if !is_stun && to_remote_relay { self.remote_relay_bytes_sent += bytes.len() as u64; }
                let n = bytes.len();
                routed.push((bytes, to));
                n
            };
            if !is_stun { if let Some(f) = from {
                if self.selected != Some((f, to)) && self.ice_trace { eprintln!("[{}] selected {f} -> {to}", if self.is_host { "host" } else { "client" }); }
                self.selected = Some((f, to));
            } }
            // On the selected pair with a relay at either end, TURN carries (and bills) it.
            if from.is_some() && self.selected == from.map(|f| (f, to)) && (via_own_relay || to_remote_relay) {
                self.relayed_bytes += wire as u64;
            }
            if is_stun && self.ice_trace { eprintln!("[{}] stun {:?} -> {to} ({wire} bytes{})", if self.is_host { "host" } else { "client" }, from, if via_own_relay { ", relayed" } else { "" }); }
        }
        routed
    }

    fn ice_stats(&self) -> PhorosIceStats {
        let mut stats = PhorosIceStats { remote_relay_bytes_sent: self.remote_relay_bytes_sent, relayed_bytes: self.relayed_bytes, ..Default::default() };
        let Some(g) = self.gatherer.as_ref() else {
            // no ICE servers: host to host, as before BEAM-154
            if self.connected { stats.local_type = PHOROS_CANDIDATE_HOST; stats.remote_type = PHOROS_CANDIDATE_HOST; }
            return stats;
        };
        stats.relayed_bytes_sent = g.relayed_bytes_sent();
        let Some((from, to)) = self.selected else { return stats };
        let remote = self.remote_candidates.iter().find(|(_, a)| *a == to).map(|(k, _)| *k);
        let local = if Some(from) == g.relay() {
            Kind::Relay
        } else if remote == Some(Kind::Host) {
            Kind::Host
        } else if g.has_srflx() {
            Kind::Srflx
        } else {
            Kind::Prflx
        };
        stats.local_type = local.code();
        stats.remote_type = remote.unwrap_or(Kind::Prflx).code();
        stats
    }
}

/// Sets the ICE servers for `phoros_peer_run_own_socket`, as WebRTC JSON:
/// `[{"urls": ["stun:…", "turn:…?transport=udp"], "username": "…", "credential": "…"}]`.
/// Call before `run_own_socket`. A list with no usable server (none, or TURN over TCP/TLS
/// only) leaves the peer exactly as without the call: host candidate only. On a host it
/// also turns ICE lite off, since a lite agent only has host candidates and never sends a
/// check, which hole punching needs.
#[no_mangle]
pub unsafe extern "C" fn phoros_peer_set_ice_servers(peer: *mut PhorosPeer, json: *const c_char) -> i32 {
    if peer.is_null() { return PHOROS_ERR_NULL; }
    let Some(json) = cstr(json) else { return PHOROS_ERR_NULL };
    let peer = &*peer;
    match guard(|| {
        let servers = turn::parse_ice_servers(&json).map_err(|_| PHOROS_ERR_INVALID)?;
        let urls = turn::server_urls(&servers);
        let mut inner = peer.inner.lock().map_err(|_| PHOROS_ERR_POISONED)?;
        if inner.running { return Err(PHOROS_ERR_INVALID); }
        if !urls.is_empty() {
            // Nothing has been negotiated yet (set_remote declares the channels and media), so
            // the Rtc can be rebuilt at the internet datagram size.
            let (is_host, addr) = (inner.is_host, inner.local_addr);
            inner.rtc = new_rtc(is_host, addr, internet_mtu())?;
            if is_host { inner.rtc.direct_api().set_ice_lite(false); }
        }
        inner.ice_servers = urls;
        Ok(())
    }) { Ok(()) => PHOROS_OK, Err(e) => e }
}

/// Blocks until candidate gathering finishes, at most `timeout_ms`. `PHOROS_OK` when it has
/// (at once without ICE servers), `PHOROS_ERR_BUSY` on timeout. Gathering itself gives up
/// 1.5 s after `run_own_socket`.
#[no_mangle]
pub unsafe extern "C" fn phoros_peer_wait_gathered(peer: *mut PhorosPeer, timeout_ms: u32) -> i32 {
    if peer.is_null() { return PHOROS_ERR_NULL; }
    let peer = &*peer;
    let (lock, cv) = &*peer.gathered;
    let Ok(done) = lock.lock() else { return PHOROS_ERR_POISONED };
    match cv.wait_timeout_while(done, Duration::from_millis(timeout_ms as u64), |d| !*d) {
        Ok((done, _)) => if *done { PHOROS_OK } else { PHOROS_ERR_BUSY },
        Err(_) => PHOROS_ERR_POISONED,
    }
}

/// Writes the local candidates, one `"<typ> <ip:port>"` per line (`host`, `srflx`, `relay`),
/// NUL terminated. Returns the length, or `PHOROS_ERR_TOO_LARGE` if `capacity` is short.
/// Without ICE servers: the one host candidate.
#[no_mangle]
pub unsafe extern "C" fn phoros_peer_local_candidates(peer: *mut PhorosPeer, out: *mut c_char, capacity: usize) -> i32 {
    if peer.is_null() || out.is_null() { return PHOROS_ERR_NULL; }
    let peer = &*peer;
    match guard(|| {
        let inner = peer.inner.lock().map_err(|_| PHOROS_ERR_POISONED)?;
        let lines: Vec<String> = match inner.gatherer.as_ref() {
            Some(g) => g.candidates().iter().map(|(k, a)| format!("{} {}", k.name(), a)).collect(),
            None => vec![format!("host {}", inner.local_addr)],
        };
        let text = lines.join("\n");
        let bytes = text.as_bytes();
        if bytes.len() + 1 > capacity { return Err(PHOROS_ERR_TOO_LARGE); }
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), out as *mut u8, bytes.len());
        *out.add(bytes.len()) = 0;
        Ok(bytes.len() as i32)
    }) { Ok(n) => n, Err(e) => e }
}

/// Adds the other side's candidates, one `"<typ> <ip:port>"` per line (`host`, `srflx`,
/// `relay`; other lines are skipped). Call after `set_remote`. `added` (may be null) gets
/// how many were new.
#[no_mangle]
pub unsafe extern "C" fn phoros_peer_add_remote_candidates(peer: *mut PhorosPeer, list: *const c_char, now_us: i64, added: *mut u32) -> i32 {
    if peer.is_null() { return PHOROS_ERR_NULL; }
    let Some(list) = cstr(list) else { return PHOROS_ERR_NULL };
    let peer = &*peer;
    let result = guard(|| {
        let mut inner = peer.inner.lock().map_err(|_| PHOROS_ERR_POISONED)?;
        let mut count = 0u32;
        for line in list.lines() {
            let Some((kind, addr)) = turn::parse_candidate(line) else { continue };
            let c = match kind {
                Kind::Host => Candidate::host(addr, Protocol::Udp),
                Kind::Srflx | Kind::Prflx => Candidate::server_reflexive(addr, addr, Protocol::Udp),
                Kind::Relay => Candidate::relayed(addr, addr, Protocol::Udp),
            };
            let Ok(c) = c else { continue };
            if inner.remote_candidates.iter().any(|(k, a)| *k == kind && *a == addr) { continue; }
            inner.rtc.add_remote_candidate(c);
            inner.remote_candidates.push((kind, addr));
            if let Some(g) = inner.gatherer.as_mut() { g.add_remote_ip(addr.ip(), Instant::now()); }
            count += 1;
        }
        let at = inner.instant(now_us);
        inner.rtc.handle_input(Input::Timeout(at)).map_err(|_| PHOROS_ERR_PANIC)?;
        if !added.is_null() { *added = count; }
        Ok(())
    });
    if let Ok(p) = peer.poke.lock() {
        if let Some((sock, to)) = p.as_ref() { let _ = sock.send_to(&[0u8], to); }
    }
    match result { Ok(()) => PHOROS_OK, Err(e) => e }
}

/// The selected pair's candidate types and the bytes that went through TURN.
#[no_mangle]
pub unsafe extern "C" fn phoros_peer_ice_stats(peer: *mut PhorosPeer, out: *mut PhorosIceStats) -> i32 {
    if peer.is_null() || out.is_null() { return PHOROS_ERR_NULL; }
    let peer = &*peer;
    match guard(|| {
        let inner = peer.inner.lock().map_err(|_| PHOROS_ERR_POISONED)?;
        *out = inner.ice_stats();
        Ok(())
    }) { Ok(()) => PHOROS_OK, Err(e) => e }
}

/// HMAC-SHA1 from the platform's crypto provider, for STUN/TURN message integrity.
pub fn sha1_hmac_provider() -> &'static dyn str0m::crypto::Sha1HmacProvider {
    crypto_provider().sha1_hmac_provider
}

/// Sets SO_NET_SERVICE_TYPE on the socket: 0 best effort, 3 video (NET_SERVICE_TYPE_VI, the
/// class the TCP stream uses), 4 voice (NET_SERVICE_TYPE_VO). On Wi-Fi this picks the WMM
/// access category, which decides how long a datagram waits for airtime.
#[cfg(any(target_os = "macos", target_os = "ios"))]
fn set_service_class(socket: &UdpSocket, class: i32) {
    use std::os::fd::AsRawFd;
    const SOL_SOCKET: i32 = 0xffff;
    const SO_NET_SERVICE_TYPE: i32 = 0x1116;
    extern "C" { fn setsockopt(fd: i32, level: i32, name: i32, value: *const c_void, len: u32) -> i32; }
    if class <= 0 { return; }
    unsafe { setsockopt(socket.as_raw_fd(), SOL_SOCKET, SO_NET_SERVICE_TYPE, &class as *const i32 as *const c_void, 4); }
}
#[cfg(not(any(target_os = "macos", target_os = "ios")))]
fn set_service_class(_socket: &UdpSocket, _class: i32) {}

/// Chooses the socket's service class before `phoros_peer_run_own_socket`: 0 best effort,
/// 3 video (default), 4 voice.
#[no_mangle]
pub unsafe extern "C" fn phoros_peer_set_service_class(peer: *mut PhorosPeer, class: i32) -> i32 {
    if peer.is_null() { return PHOROS_ERR_NULL; }
    (*peer).service_class.store(class, Ordering::Relaxed);
    PHOROS_OK
}

/// Harness stats: `out[0]` = last send -> wire delay in micros, `out[1]` = the worst so far
/// (reset to 0 on read), `out[2]` = micros since the last datagram was read off the socket.
#[no_mangle]
pub unsafe extern "C" fn phoros_peer_stats(peer: *mut PhorosPeer, out: *mut i64) -> i32 {
    if peer.is_null() || out.is_null() { return PHOROS_ERR_NULL; }
    let peer = &*peer;
    *out.add(0) = peer.wire_delay_last_us.load(Ordering::Relaxed);
    *out.add(1) = peer.wire_delay_max_us.swap(0, Ordering::Relaxed);
    // out[2]: micros since the last datagram was read off the socket (-1 before any)
    let r = peer.last_recv_us.load(Ordering::Relaxed);
    *out.add(2) = if r < 0 { -1 } else { peer.stats_base.elapsed().as_micros() as i64 - r };
    PHOROS_OK
}

/// The socket thread runs at user-interactive QoS: on iOS a default-priority thread wakes
/// 1-5 ms late under load (harness: send -> wire p90 4 ms on the phone, 0.2 ms simulator).
#[cfg(any(target_os = "macos", target_os = "ios"))]
fn raise_thread_priority() {
    const QOS_CLASS_USER_INTERACTIVE: u32 = 0x21;
    extern "C" { fn pthread_set_qos_class_self_np(qos_class: u32, relative_priority: i32) -> i32; }
    unsafe { pthread_set_qos_class_self_np(QOS_CLASS_USER_INTERACTIVE, 0); }
}
#[cfg(not(any(target_os = "macos", target_os = "ios")))]
fn raise_thread_priority() {}

/// Datagram-level XOR FEC. A repair datagram: magic 0xFE 0xC0, group id (u32), k (u8), then
/// for each member its length (u16) and the XOR of the members padded to the longest. The
/// magic byte is outside RTP/DTLS/STUN ranges, so nothing else claims it.
const FEC_MAGIC: [u8; 2] = [0xFE, 0xC0];

struct FecEncoder { k: usize, group: u32, members: Vec<Vec<u8>> }
impl FecEncoder {
    fn new(k: usize) -> Self { Self { k, group: 0, members: Vec::new() } }
    fn push(&mut self, datagram: &[u8]) -> Option<Vec<u8>> {
        if self.k == 0 { return None; }
        self.members.push(datagram.to_vec());
        // flush at the end of a frame (RTP marker bit, in the clear under SRTP) or at k
        let end_of_frame = datagram.len() > 12 && datagram[0] >> 6 == 2 && datagram[1] & 0x80 != 0;
        if self.members.len() < self.k && !end_of_frame { return None; }
        let k = self.members.len();
        let longest = self.members.iter().map(|m| m.len()).max().unwrap_or(0);
        let mut out = Vec::with_capacity(9 + 2 * k + longest);
        out.extend_from_slice(&FEC_MAGIC);
        out.extend_from_slice(&self.group.to_be_bytes());
        out.push(k as u8);
        for m in &self.members { out.extend_from_slice(&(m.len() as u16).to_be_bytes()); }
        let mut xor = vec![0u8; longest];
        for m in &self.members { for (i, b) in m.iter().enumerate() { xor[i] ^= b; } }
        out.extend_from_slice(&xor);
        self.members.clear();
        self.group = self.group.wrapping_add(1);
        Some(out)
    }
}

/// Tracks the last media datagrams seen; a repair datagram whose group is missing exactly one
/// member yields that member. Groups are counted on the sender's sequence of media datagrams,
/// so the receiver keeps them in arrival order and lets the repair say which group it is:
/// the k datagrams before repair `g` are group g, in send order, minus what was lost.
struct FecDecoder { recent: std::collections::VecDeque<Vec<u8>> }
impl FecDecoder {
    fn new() -> Self { Self { recent: std::collections::VecDeque::with_capacity(64) } }
    fn is_repair(d: &[u8]) -> bool { d.len() > 9 && d[0] == FEC_MAGIC[0] && d[1] == FEC_MAGIC[1] }
    fn saw(&mut self, d: &[u8]) {
        if self.recent.len() >= 64 { self.recent.pop_front(); }
        self.recent.push_back(d.to_vec());
    }
    fn repair(&mut self, r: &[u8]) -> Option<Vec<u8>> {
        let k = r[6] as usize;
        if k == 0 || r.len() < 7 + 2 * k { return None; }
        let lens: Vec<usize> = (0..k).map(|i| u16::from_be_bytes([r[7 + 2 * i], r[8 + 2 * i]]) as usize).collect();
        let xor = &r[7 + 2 * k..];
        let n = self.recent.len();
        // all k members present: the last k arrivals match the group's lengths
        if n >= k && (0..k).all(|i| self.recent[n - k + i].len() == lens[i]) { self.recent.clear(); return None; }
        // one member missing: the last k-1 arrivals are the group minus one position
        if n < k - 1 { return None; }
        let present: Vec<&Vec<u8>> = (n - (k - 1)..n).map(|i| &self.recent[i]).collect();
        for missing in 0..k {
            let expected: Vec<usize> = (0..k).filter(|i| *i != missing).map(|i| lens[i]).collect();
            if present.iter().map(|d| d.len()).collect::<Vec<_>>() != expected { continue; }
            let mut rec = xor.to_vec();
            for d in &present { for (i, b) in d.iter().enumerate() { rec[i] ^= b; } }
            rec.truncate(lens[missing]);
            self.recent.clear();
            return Some(rec);
        }
        None
    }
}

#[cfg(test)]
mod fec_tests {
    use super::*;
    fn rtp(seq: u8, len: usize, marker: bool) -> Vec<u8> {
        let mut d = vec![0u8; len];
        d[0] = 0x80; d[1] = if marker { 0x80 | 96 } else { 96 }; d[3] = seq;
        for i in 12..len { d[i] = (i as u8).wrapping_mul(seq); }
        d
    }
    #[test]
    fn repairs_one_lost_datagram_anywhere_in_the_group() {
        for missing in 0..4 {
            let group: Vec<Vec<u8>> = (0..4).map(|i| rtp(i as u8 + 1, 300 + 50 * i, i == 3)).collect();
            let mut enc = FecEncoder::new(8);
            let mut repair = None;
            for d in &group { if let Some(r) = enc.push(d) { repair = Some(r); } }
            let repair = repair.expect("marker flushes the group");
            let mut dec = FecDecoder::new();
            for (i, d) in group.iter().enumerate() { if i != missing { dec.saw(d); } }
            assert!(FecDecoder::is_repair(&repair));
            assert_eq!(dec.repair(&repair), Some(group[missing].clone()), "missing {}", missing);
        }
    }
    #[test]
    fn nothing_lost_yields_nothing() {
        let group: Vec<Vec<u8>> = (0..4).map(|i| rtp(i as u8 + 1, 400, i == 3)).collect();
        let mut enc = FecEncoder::new(8);
        let mut repair = None;
        for d in &group { if let Some(r) = enc.push(d) { repair = Some(r); } }
        let mut dec = FecDecoder::new();
        for d in &group { dec.saw(d); }
        assert_eq!(dec.repair(&repair.unwrap()), None);
    }
}
