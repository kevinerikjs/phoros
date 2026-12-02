//! ICE servers on the peer's own socket (BEAM-154): gathering, a relay-only session through
//! TURN, and the unchanged host-only path.
//!
//! By default the TURN server is `MiniTurn` below, a small in-process relay that speaks the
//! parts of RFC 8656 the core uses (and rotates its nonce once, to exercise 438). To run the
//! same tests against a real server, such as coturn:
//!
//! ```text
//! turnserver -n --listening-ip=127.0.0.1 --relay-ip=127.0.0.1 --listening-port=34780 \
//!   --min-port=49160 --max-port=49200 --allow-loopback-peers --lt-cred-mech \
//!   --user=phoros:secret --realm=phoros.test --no-tls --no-dtls --no-cli
//! PHOROS_TEST_TURN=127.0.0.1:34780 PHOROS_TEST_TURN_USER=phoros PHOROS_TEST_TURN_PASS=secret \
//!   cargo test --test turn_relay -- --nocapture
//! ```
//!
//! Or with any WebRTC `iceServers` JSON in a file, such as Cloudflare Realtime's: set
//! `PHOROS_TEST_ICE_JSON_FILE` to its path and `PHOROS_TEST_BIND_IP` to the machine's LAN
//! address (a socket bound to 127.0.0.1 cannot reach a server on the internet).
use phoros_core::peer::*;
use phoros_core::stun::{self, Message};
use std::collections::{HashMap, HashSet};
use std::ffi::{c_void, CString};
use std::net::{IpAddr, SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

struct Side { connected: AtomicBool, gathered: AtomicUsize, received: AtomicUsize, frames: AtomicUsize, last: Mutex<Vec<u8>> }
impl Side {
    fn new() -> Arc<Side> { Arc::new(Side { connected: AtomicBool::new(false), gathered: AtomicUsize::new(0), received: AtomicUsize::new(0), frames: AtomicUsize::new(0), last: Default::default() }) }
}

unsafe extern "C" fn on_event(user: *mut c_void, kind: u32, value: i64) {
    let side = &*(user as *const Side);
    if kind == PHOROS_PEER_EVENT_CONNECTED { side.connected.store(true, Ordering::SeqCst); }
    if kind == PHOROS_PEER_EVENT_GATHERED { side.gathered.store(value as usize + 1, Ordering::SeqCst); }
}
unsafe extern "C" fn on_data(user: *mut c_void, channel: u32, bytes: *const u8, len: usize) {
    let side = &*(user as *const Side);
    if channel == PHOROS_CHANNEL_VIDEO { side.frames.fetch_add(1, Ordering::SeqCst); return; }
    side.received.fetch_add(1, Ordering::SeqCst);
    *side.last.lock().unwrap() = std::slice::from_raw_parts(bytes, len).to_vec();
}

/// One test at a time: the relay policy travels in an environment variable read when the
/// socket starts.
static SERIAL: Mutex<()> = Mutex::new(());

fn text(f: impl Fn(*mut i8, usize) -> i32) -> String {
    let mut buf = vec![0i8; 2048];
    let n = f(buf.as_mut_ptr(), buf.len());
    assert!(n >= 0, "status {n}");
    buf.iter().take_while(|b| **b != 0).map(|b| *b as u8 as char).collect()
}

unsafe fn info(peer: *mut PhorosPeer) -> CString { CString::new(text(|p, n| phoros_peer_local_info(peer, p, n))).unwrap() }
unsafe fn candidates(peer: *mut PhorosPeer) -> String { text(|p, n| phoros_peer_local_candidates(peer, p, n)) }
unsafe fn stats(peer: *mut PhorosPeer) -> PhorosIceStats {
    let mut s = PhorosIceStats::default();
    assert_eq!(phoros_peer_ice_stats(peer, &mut s), 0);
    s
}

/// The TURN server for a test: the one in PHOROS_TEST_TURN, or a MiniTurn.
struct Server { json: String, mini: Option<MiniTurn>, real: bool }
fn server() -> Server {
    // a whole WebRTC iceServers list, such as Cloudflare Realtime's generate-ice-servers answer
    if let Ok(path) = std::env::var("PHOROS_TEST_ICE_JSON_FILE") {
        println!("using the ICE servers in {path}");
        return Server { json: std::fs::read_to_string(path).unwrap(), mini: None, real: true };
    }
    if let Ok(addr) = std::env::var("PHOROS_TEST_TURN") {
        let user = std::env::var("PHOROS_TEST_TURN_USER").unwrap_or("phoros".into());
        let pass = std::env::var("PHOROS_TEST_TURN_PASS").unwrap_or("secret".into());
        println!("using the TURN server at {addr}");
        return Server { json: format!(r#"[{{"urls":["stun:{addr}","turn:{addr}?transport=udp"],"username":"{user}","credential":"{pass}"}}]"#), mini: None, real: true };
    }
    let mini = MiniTurn::start("phoros", "secret");
    let addr = mini.addr;
    Server { json: format!(r#"[{{"urls":["stun:{addr}","turn:{addr}?transport=udp"],"username":"phoros","credential":"secret"}}]"#), mini: Some(mini), real: false }
}

fn bind_ip() -> String { std::env::var("PHOROS_TEST_BIND_IP").unwrap_or("127.0.0.1".into()) }

/// An Annex B "frame": one NAL of the requested size.
fn annexb(size: usize, idr: bool) -> Vec<u8> {
    let mut v = vec![0, 0, 0, 1, if idr { 0x65 } else { 0x41 }];
    v.extend((0..size).map(|i| (i % 251) as u8 + 1));
    v
}

fn wait(timeout: Duration, f: impl Fn() -> bool) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline { if f() { return true; } std::thread::sleep(Duration::from_millis(5)); }
    f()
}

/// Two peers, ICE servers on both. `relay_only`: PHOROS_ICE_POLICY=relay, so the session
/// can only work through TURN. Returns both peers' stats after an exchange on the reliable
/// and realtime lanes and a burst of video.
fn session(base_port: u16, relay_only: bool) -> (PhorosIceStats, PhorosIceStats, String, String) {
    let srv = server();
    let host_side = Side::new();
    let client_side = Side::new();
    let ip = bind_ip();
    let host_addr = CString::new(format!("{ip}:{base_port}")).unwrap();
    let client_addr = CString::new(format!("{ip}:{}", base_port + 1)).unwrap();
    let json = CString::new(srv.json.clone()).unwrap();
    unsafe {
        let host = phoros_peer_create(Arc::as_ptr(&host_side) as *mut c_void, Some(on_event), Some(on_data), true, host_addr.as_ptr());
        let client = phoros_peer_create(Arc::as_ptr(&client_side) as *mut c_void, Some(on_event), Some(on_data), false, client_addr.as_ptr());
        assert_eq!(phoros_peer_set_ice_servers(host, json.as_ptr()), 0);
        assert_eq!(phoros_peer_set_ice_servers(client, json.as_ptr()), 0);
        if relay_only { std::env::set_var("PHOROS_ICE_POLICY", "relay"); }
        let t0 = Instant::now();
        assert_eq!(phoros_peer_run_own_socket(host), 0);
        assert_eq!(phoros_peer_run_own_socket(client), 0);
        std::env::remove_var("PHOROS_ICE_POLICY");
        assert_eq!(phoros_peer_set_ice_servers(host, json.as_ptr()), phoros_core::PHOROS_ERR_INVALID, "too late after run");
        assert_eq!(phoros_peer_wait_gathered(host, 3000), 0);
        assert_eq!(phoros_peer_wait_gathered(client, 3000), 0);
        let gather_time = t0.elapsed();
        let (host_cands, client_cands) = (candidates(host), candidates(client));
        println!("gathered in {gather_time:?}\n host:\n{host_cands}\n client:\n{client_cands}");
        assert!(gather_time < Duration::from_millis(1700), "gathering within its budget: {gather_time:?}");
        assert!(wait(Duration::from_millis(500), || host_side.gathered.load(Ordering::SeqCst) > 0), "GATHERED event");
        assert!(host_cands.lines().any(|l| l.starts_with("relay ")), "host has a relay candidate");
        assert!(client_cands.lines().any(|l| l.starts_with("relay ")), "client has a relay candidate");
        if relay_only {
            assert!(host_cands.lines().all(|l| l.starts_with("relay ")), "relay policy lists only relay candidates");
        } else {
            assert_eq!(host_cands.lines().next(), Some(format!("host {ip}:{base_port}").as_str()), "host candidate first");
        }

        // the offer/answer: bootstrap info + address, then the candidate lists
        let (hi, ci) = (info(host), info(client));
        assert_eq!(phoros_peer_set_remote(client, hi.as_ptr(), host_addr.as_ptr(), 0), 0);
        let hc = CString::new(host_cands.clone()).unwrap();
        let mut added = 0u32;
        assert_eq!(phoros_peer_add_remote_candidates(client, hc.as_ptr(), 0, &mut added), 0);
        assert!(added >= 1);
        assert_eq!(phoros_peer_set_remote(host, ci.as_ptr(), client_addr.as_ptr(), 0), 0);
        let cc = CString::new(client_cands.clone()).unwrap();
        assert_eq!(phoros_peer_add_remote_candidates(host, cc.as_ptr(), 0, std::ptr::null_mut()), 0);

        assert!(wait(Duration::from_secs(10), || host_side.connected.load(Ordering::SeqCst) && client_side.connected.load(Ordering::SeqCst)), "both connected");
        println!("connected in {:?}", t0.elapsed());

        // reliable lane, client to host; realtime lane, host to client
        let msg = b"hello through the relay".to_vec();
        assert!(wait(Duration::from_secs(5), || phoros_peer_send(client, PHOROS_CHANNEL_RELIABLE, msg.as_ptr(), msg.len()) == 0), "reliable send accepted");
        assert!(wait(Duration::from_secs(5), || host_side.received.load(Ordering::SeqCst) > 0), "host received");
        assert_eq!(*host_side.last.lock().unwrap(), msg);
        for i in 0..100u32 {
            let m = i.to_le_bytes();
            assert_eq!(phoros_peer_send(host, PHOROS_CHANNEL_REALTIME, m.as_ptr(), m.len()), 0);
            std::thread::sleep(Duration::from_micros(500));
        }
        wait(Duration::from_secs(3), || client_side.received.load(Ordering::SeqCst) >= 100);
        let got = client_side.received.load(Ordering::SeqCst);
        println!("realtime lane: {got}/100");
        assert!(got >= 95, "realtime lane delivered: {got}");

        // video: a 100 KB keyframe and 60 deltas of 10 KB
        let key = annexb(100_000, true);
        assert_eq!(phoros_peer_send_video(host, key.as_ptr(), key.len(), 1_000_000, PHOROS_CODEC_H264, true), 0);
        let mut sent = 1;
        for i in 0..60u64 {
            let d = annexb(10_000, false);
            if phoros_peer_send_video(host, d.as_ptr(), d.len(), (1_000_000 + (i + 1) * 16_666) as i64, PHOROS_CODEC_H264, false) == 0 { sent += 1; }
            std::thread::sleep(Duration::from_millis(16));
        }
        wait(Duration::from_secs(3), || client_side.frames.load(Ordering::SeqCst) >= sent);
        let frames = client_side.frames.load(Ordering::SeqCst);
        println!("video: {frames}/{sent} frames");
        assert!(frames >= sent - 2, "video frames: {frames} of {sent}");

        let (hs, cs) = (stats(host), stats(client));
        println!("host stats {hs:?}\nclient stats {cs:?}");
        if let Some(m) = &srv.mini { println!("mini TURN relayed {} datagrams, {} bytes", m.relayed.load(Ordering::SeqCst), m.relayed_bytes.load(Ordering::SeqCst)); }
        phoros_peer_destroy(client);
        phoros_peer_destroy(host);
        if let Some(m) = &srv.mini {
            // both allocations freed with a zero-lifetime Refresh on the way out
            assert!(wait(Duration::from_secs(1), || m.deallocated.load(Ordering::SeqCst) == 2), "deallocated: {}", m.deallocated.load(Ordering::SeqCst));
            assert!(m.stale_nonces.load(Ordering::SeqCst) > 0, "a stale nonce was answered");
        }
        let _ = srv.real;
        (hs, cs, host_cands, client_cands)
    }
}


#[test]
fn relay_only_session_runs_through_turn() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let (host, client, _, _) = session(39101, true);
    assert_eq!(host.local_type, PHOROS_CANDIDATE_RELAY);
    assert_eq!(client.local_type, PHOROS_CANDIDATE_RELAY);
    assert_eq!(host.remote_type, PHOROS_CANDIDATE_RELAY);
    assert!(host.relayed_bytes_sent > 100_000, "the video went through the relay: {}", host.relayed_bytes_sent);
    assert!(host.relayed_bytes > 100_000 && host.relayed_bytes <= host.relayed_bytes_sent, "usage counts the selected pair: {host:?}");
    assert!(client.relayed_bytes_sent > 0);
}

#[test]
fn ice_servers_set_but_the_direct_path_wins() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let (host, client, host_cands, _) = session(39111, false);
    assert!(host_cands.contains("relay "));
    if std::env::var("PHOROS_TEST_ICE_JSON_FILE").is_ok() {
        // On a LAN address the machine's firewall may refuse an unsigned test binary's
        // inbound host traffic, so with external servers only the session itself is checked.
        println!("external servers: host path {} / client path {}", host.local_type, client.local_type);
        let relayed = |s: &PhorosIceStats| s.local_type == PHOROS_CANDIDATE_RELAY || s.remote_type == PHOROS_CANDIDATE_RELAY;
        if relayed(&host) { assert!(host.relayed_bytes > 100_000, "host usage counted: {host:?}"); }
        return;
    }
    assert_eq!(host.local_type, PHOROS_CANDIDATE_HOST, "{host:?}");
    assert_eq!(client.local_type, PHOROS_CANDIDATE_HOST, "{client:?}");
    // only the connectivity checks on the relay pairs went through TURN, never the media
    assert!(host.relayed_bytes_sent < 20_000, "no media relayed on a direct path: {}", host.relayed_bytes_sent);
    assert_eq!(host.relayed_bytes, 0, "nothing counted as usage on a direct pair");
    assert_eq!(client.relayed_bytes, 0);
}

#[test]
fn without_ice_servers_only_the_host_candidate() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let side = Side::new();
    let addr = CString::new("127.0.0.1:39121").unwrap();
    unsafe {
        let peer = phoros_peer_create(Arc::as_ptr(&side) as *mut c_void, Some(on_event), Some(on_data), true, addr.as_ptr());
        // a list with nothing usable changes nothing
        let tcp_only = CString::new(r#"[{"urls":["turns:turn.example.com:5349?transport=tcp"],"username":"u","credential":"c"}]"#).unwrap();
        assert_eq!(phoros_peer_set_ice_servers(peer, tcp_only.as_ptr()), 0);
        let bad = CString::new("{not json").unwrap();
        assert_eq!(phoros_peer_set_ice_servers(peer, bad.as_ptr()), phoros_core::PHOROS_ERR_INVALID);
        assert_eq!(phoros_peer_run_own_socket(peer), 0);
        assert_eq!(phoros_peer_wait_gathered(peer, 0), 0, "gathered at once");
        assert_eq!(candidates(peer), "host 127.0.0.1:39121");
        assert_eq!(stats(peer), PhorosIceStats::default());
        std::thread::sleep(Duration::from_millis(50));
        assert_eq!(side.gathered.load(Ordering::SeqCst), 0, "no GATHERED event without ICE servers");
        phoros_peer_destroy(peer);
    }
}

#[test]
fn gathering_gives_up_on_a_silent_server_within_budget() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let silent = UdpSocket::bind("127.0.0.1:0").unwrap(); // reads nothing, answers nothing
    let at = silent.local_addr().unwrap();
    let side = Side::new();
    let addr = CString::new("127.0.0.1:39131").unwrap();
    let json = CString::new(format!(r#"[{{"urls":["stun:{at}","turn:{at}"],"username":"u","credential":"c"}}]"#)).unwrap();
    unsafe {
        let peer = phoros_peer_create(Arc::as_ptr(&side) as *mut c_void, Some(on_event), Some(on_data), false, addr.as_ptr());
        assert_eq!(phoros_peer_set_ice_servers(peer, json.as_ptr()), 0);
        let t0 = Instant::now();
        assert_eq!(phoros_peer_run_own_socket(peer), 0);
        assert_eq!(phoros_peer_wait_gathered(peer, 100), phoros_core::PHOROS_ERR_BUSY, "still gathering at 100 ms");
        assert_eq!(phoros_peer_wait_gathered(peer, 3000), 0);
        let took = t0.elapsed();
        println!("gave up after {took:?}");
        assert!(took >= Duration::from_millis(1400) && took < Duration::from_millis(1700), "{took:?}");
        assert_eq!(candidates(peer), "host 127.0.0.1:39131");
        phoros_peer_destroy(peer);
    }
}

// MARK: MiniTurn

/// A TURN server just big enough for these tests: long-term credentials with a 401 round,
/// a nonce that goes stale once after the first allocation, Allocate, CreatePermission,
/// ChannelBind, Refresh (lifetime 0 deallocates), Send/Data indications and ChannelData,
/// and STUN Binding. Permissions are enforced both ways.
struct MiniTurn {
    addr: SocketAddr,
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
    relayed: Arc<AtomicU64>,
    relayed_bytes: Arc<AtomicU64>,
    deallocated: Arc<AtomicUsize>,
    stale_nonces: Arc<AtomicUsize>,
}

struct Allocation { relay: UdpSocket, relay_addr: SocketAddr, perms: HashSet<IpAddr>, by_number: HashMap<u16, SocketAddr>, by_peer: HashMap<SocketAddr, u16> }

impl Drop for MiniTurn {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(h) = self.handle.take() { let _ = h.join(); }
    }
}

impl MiniTurn {
    fn start(user: &'static str, pass: &'static str) -> MiniTurn {
        let socket = UdpSocket::bind("127.0.0.1:0").unwrap();
        socket.set_nonblocking(true).unwrap();
        let addr = socket.local_addr().unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let (relayed, relayed_bytes, deallocated, stale_nonces) = (Arc::new(AtomicU64::new(0)), Arc::new(AtomicU64::new(0)), Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
        let (s, r, rb, d, sn) = (stop.clone(), relayed.clone(), relayed_bytes.clone(), deallocated.clone(), stale_nonces.clone());
        let handle = std::thread::spawn(move || {
            let p = sha1_hmac_provider();
            let hmac = move |k: &[u8], d: &[&[u8]]| p.sha1_hmac(k, d);
            let realm = "phoros.test";
            let key = stun::long_term_key(user, realm, pass);
            let mut nonce = String::from("nonce-1");
            let mut rotated = false;
            let mut allocs: HashMap<SocketAddr, Allocation> = HashMap::new();
            let mut buf = vec![0u8; 4096];
            while !s.load(Ordering::SeqCst) {
                let mut idle = true;
                while let Ok((n, src)) = socket.recv_from(&mut buf) {
                    idle = false;
                    let b = &buf[..n];
                    if let Some((number, data)) = stun::parse_channel_data(b) {
                        if let Some(a) = allocs.get(&src) {
                            if let Some(peer) = a.by_number.get(&number) { let _ = a.relay.send_to(data, peer); }
                        }
                        continue;
                    }
                    let Some(m) = Message::decode(b) else { continue };
                    let reply = |class: u8| Message::new(m.method, class, m.txid);
                    if m.method == stun::BINDING && m.class == stun::REQUEST {
                        let mut ok = reply(stun::SUCCESS);
                        ok.add_xor_address(stun::ATTR_XOR_MAPPED_ADDRESS, src);
                        let _ = socket.send_to(&ok.encode(None, None, true), src);
                        continue;
                    }
                    if m.method == stun::SEND && m.class == stun::INDICATION {
                        if let (Some(a), Some(peer), Some(data)) = (allocs.get(&src), m.xor_address(stun::ATTR_XOR_PEER_ADDRESS), m.attr(stun::ATTR_DATA)) {
                            if a.perms.contains(&peer.ip()) { let _ = a.relay.send_to(data, peer); }
                        }
                        continue;
                    }
                    if m.class != stun::REQUEST { continue; }
                    let error = |code: u16, with_nonce: Option<&str>| {
                        let mut e = reply(stun::ERROR);
                        e.add(stun::ATTR_ERROR_CODE, vec![0, 0, (code / 100) as u8, (code % 100) as u8]);
                        if let Some(n) = with_nonce { e.add(stun::ATTR_REALM, realm.as_bytes().to_vec()); e.add(stun::ATTR_NONCE, n.as_bytes().to_vec()); }
                        e.encode(None, None, true)
                    };
                    if m.attr(stun::ATTR_MESSAGE_INTEGRITY).is_none() || !stun::verify(b, &key, &hmac) {
                        let _ = socket.send_to(&error(401, Some(&nonce)), src);
                        continue;
                    }
                    if m.string(stun::ATTR_NONCE).as_deref() != Some(nonce.as_str()) {
                        sn.fetch_add(1, Ordering::SeqCst);
                        let _ = socket.send_to(&error(438, Some(&nonce)), src);
                        continue;
                    }
                    let mut ok = reply(stun::SUCCESS);
                    match m.method {
                        stun::ALLOCATE => {
                            if !allocs.contains_key(&src) {
                                let relay = UdpSocket::bind("127.0.0.1:0").unwrap();
                                relay.set_nonblocking(true).unwrap();
                                let relay_addr = relay.local_addr().unwrap();
                                allocs.insert(src, Allocation { relay, relay_addr, perms: HashSet::new(), by_number: HashMap::new(), by_peer: HashMap::new() });
                            }
                            ok.add_xor_address(stun::ATTR_XOR_RELAYED_ADDRESS, allocs[&src].relay_addr);
                            ok.add_xor_address(stun::ATTR_XOR_MAPPED_ADDRESS, src);
                            ok.add(stun::ATTR_LIFETIME, 600u32.to_be_bytes().to_vec());
                        }
                        stun::CREATE_PERMISSION => {
                            let Some(a) = allocs.get_mut(&src) else { let _ = socket.send_to(&error(437, None), src); continue };
                            for (t, v) in &m.attrs {
                                if *t == stun::ATTR_XOR_PEER_ADDRESS { if let Some(p) = stun::parse_xor_address(v, &m.txid) { a.perms.insert(p.ip()); } }
                            }
                        }
                        stun::CHANNEL_BIND => {
                            let Some(a) = allocs.get_mut(&src) else { let _ = socket.send_to(&error(437, None), src); continue };
                            let (Some(cn), Some(peer)) = (m.attr(stun::ATTR_CHANNEL_NUMBER), m.xor_address(stun::ATTR_XOR_PEER_ADDRESS)) else { let _ = socket.send_to(&error(400, None), src); continue };
                            let number = u16::from_be_bytes([cn[0], cn[1]]);
                            a.by_number.insert(number, peer);
                            a.by_peer.insert(peer, number);
                            a.perms.insert(peer.ip());
                        }
                        stun::REFRESH => {
                            let lifetime = m.u32(stun::ATTR_LIFETIME).unwrap_or(600);
                            if lifetime == 0 && allocs.remove(&src).is_some() { d.fetch_add(1, Ordering::SeqCst); }
                            ok.add(stun::ATTR_LIFETIME, lifetime.to_be_bytes().to_vec());
                        }
                        _ => { let _ = socket.send_to(&error(400, None), src); continue; }
                    }
                    let _ = socket.send_to(&ok.encode(Some(&key), Some(&hmac), true), src);
                    // the nonce goes stale once, after the first allocation
                    if m.method == stun::ALLOCATE && !rotated { rotated = true; nonce = "nonce-2".into(); }
                }
                for (client, a) in allocs.iter() {
                    while let Ok((n, peer)) = a.relay.recv_from(&mut buf) {
                        idle = false;
                        if !a.perms.contains(&peer.ip()) { continue; }
                        let out = match a.by_peer.get(&peer) {
                            Some(number) => stun::channel_data(*number, &buf[..n]),
                            None => {
                                let mut ind = Message::new(stun::DATA, stun::INDICATION, stun::new_txid());
                                ind.add_xor_address(stun::ATTR_XOR_PEER_ADDRESS, peer);
                                ind.add(stun::ATTR_DATA, buf[..n].to_vec());
                                ind.encode(None, None, false)
                            }
                        };
                        r.fetch_add(1, Ordering::SeqCst);
                        rb.fetch_add(n as u64, Ordering::SeqCst);
                        let _ = socket.send_to(&out, client);
                    }
                }
                if idle { std::thread::sleep(Duration::from_micros(200)); }
            }
        });
        MiniTurn { addr, stop, handle: Some(handle), relayed, relayed_bytes, deallocated, stale_nonces }
    }
}
