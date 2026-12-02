//! Candidate gathering on the peer's own socket (BEAM-154): a STUN Binding for a
//! server-reflexive candidate, and a TURN client over UDP for a relay candidate. Sans-IO like
//! the rest of the core: the socket loop in peer.rs feeds datagrams from the servers in,
//! drains what to send to them, and asks when to wake up.
//!
//! TURN (RFC 8656) as Cloudflare Realtime and coturn speak it: Allocate with long-term
//! credentials (the first request draws a 401 with REALM and NONCE), CreatePermission per
//! remote IP, ChannelBind per remote address on first use, Refresh before the allocation,
//! the permissions and the channels expire. Until a channel is bound, data goes out as Send
//! indications; after, as ChannelData. Inbound ChannelData and Data indications are unwrapped
//! into (peer address, datagram).

use std::collections::{HashMap, HashSet, VecDeque};
use std::net::{IpAddr, SocketAddr, ToSocketAddrs};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use crate::stun::{self, Message};

/// Gathering finishes at this point with whatever it has.
pub const GATHER_BUDGET: Duration = Duration::from_millis(1500);
/// First retransmit interval for a request to a server; it doubles on each retransmit.
const RTO: Duration = Duration::from_millis(250);
/// Sends per request before it is given up (0, 0.25, 0.75, 1.75, 3.75 s).
const MAX_SENDS: u32 = 5;
const ALLOCATION_LIFETIME: u32 = 600;
const PERMISSION_REFRESH: Duration = Duration::from_secs(240); // permissions last 300 s
const CHANNEL_REFRESH: Duration = Duration::from_secs(540); // channel bindings last 600 s
const SOFTWARE: &[u8] = b"phoros-core";

pub type HmacFn = Box<dyn Fn(&[u8], &[&[u8]]) -> [u8; 20] + Send>;

// MARK: ICE server configuration

/// One entry of the WebRTC `iceServers` list.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IceServer {
    pub urls: Vec<String>,
    pub username: Option<String>,
    pub credential: Option<String>,
}

/// Parses `[{"urls": [...] | "...", "username"?: ..., "credential"?: ...}]`, or the same list
/// under an `iceServers` key (the shape Cloudflare's generate-ice-servers call returns).
pub fn parse_ice_servers(json: &str) -> Result<Vec<IceServer>, String> {
    let v: serde_json::Value = serde_json::from_str(json).map_err(|e| e.to_string())?;
    let list = match &v {
        serde_json::Value::Array(a) => a.clone(),
        serde_json::Value::Object(o) => match o.get("iceServers") {
            Some(serde_json::Value::Array(a)) => a.clone(),
            _ => return Err("expected a list of ICE servers".into()),
        },
        _ => return Err("expected a list of ICE servers".into()),
    };
    let mut out = Vec::new();
    for entry in list {
        let Some(o) = entry.as_object() else { return Err("ICE server is not an object".into()) };
        let urls = match o.get("urls").or_else(|| o.get("url")) {
            Some(serde_json::Value::String(s)) => vec![s.clone()],
            Some(serde_json::Value::Array(a)) => a.iter().filter_map(|u| u.as_str().map(str::to_string)).collect(),
            _ => return Err("ICE server has no urls".into()),
        };
        let s = |k: &str| o.get(k).and_then(|v| v.as_str()).map(str::to_string);
        out.push(IceServer { urls, username: s("username"), credential: s("credential") });
    }
    Ok(out)
}

/// A server the core will use: STUN for a reflexive address, TURN over UDP for a relay.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ServerUrl {
    Stun { host: String, port: u16 },
    Turn { host: String, port: u16, username: String, password: String },
}

/// `stun:host[:port]` and `turn:host[:port][?transport=udp]`. TURN over TCP or TLS
/// (`turns:`, `transport=tcp`) is skipped: the media socket is UDP.
pub fn parse_url(url: &str, username: Option<&str>, credential: Option<&str>) -> Option<ServerUrl> {
    let (scheme, rest) = url.split_once(':')?;
    let (hostport, query) = match rest.split_once('?') { Some((h, q)) => (h, Some(q)), None => (rest, None) };
    let hostport = hostport.trim_start_matches("//");
    let transport = query.and_then(|q| q.split('&').find_map(|kv| kv.strip_prefix("transport="))).unwrap_or("udp");
    let (host, port) = if let Some(stripped) = hostport.strip_prefix('[') {
        let (h, after) = stripped.split_once(']')?;
        (h.to_string(), after.strip_prefix(':').and_then(|p| p.parse().ok()).unwrap_or(3478))
    } else if let Some((h, p)) = hostport.rsplit_once(':') {
        (h.to_string(), p.parse().ok()?)
    } else {
        (hostport.to_string(), 3478)
    };
    if host.is_empty() { return None; }
    match scheme.to_ascii_lowercase().as_str() {
        "stun" => Some(ServerUrl::Stun { host, port }),
        "turn" if transport.eq_ignore_ascii_case("udp") => Some(ServerUrl::Turn {
            host, port, username: username?.to_string(), password: credential?.to_string(),
        }),
        _ => None,
    }
}

pub fn server_urls(servers: &[IceServer]) -> Vec<ServerUrl> {
    servers.iter().flat_map(|s| s.urls.iter().filter_map(|u| parse_url(u, s.username.as_deref(), s.credential.as_deref()))).collect()
}

// MARK: Candidates

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Kind { Host, Srflx, Prflx, Relay }

impl Kind {
    pub fn name(self) -> &'static str {
        match self { Kind::Host => "host", Kind::Srflx => "srflx", Kind::Prflx => "prflx", Kind::Relay => "relay" }
    }
    pub fn parse(s: &str) -> Option<Kind> {
        match s { "host" => Some(Kind::Host), "srflx" => Some(Kind::Srflx), "prflx" => Some(Kind::Prflx), "relay" => Some(Kind::Relay), _ => None }
    }
    /// The numbers in the C ABI (`PHOROS_CANDIDATE_*`).
    pub fn code(self) -> u32 {
        match self { Kind::Host => 1, Kind::Srflx => 2, Kind::Prflx => 3, Kind::Relay => 4 }
    }
}

/// `"<typ> <ip:port>"`, one per line or one per string.
pub fn parse_candidate(line: &str) -> Option<(Kind, SocketAddr)> {
    let mut parts = line.split_whitespace();
    let kind = Kind::parse(parts.next()?)?;
    let addr = parts.next()?.parse().ok()?;
    Some((kind, addr))
}

// MARK: STUN Binding

struct Binder {
    server: SocketAddr,
    txid: [u8; 12],
    bytes: Vec<u8>,
    next_at: Instant,
    rto: Duration,
    sends: u32,
    done: bool,
    mapped: Option<SocketAddr>,
}

impl Binder {
    fn new(server: SocketAddr, now: Instant) -> Self {
        let mut m = Message::request(stun::BINDING);
        m.add(stun::ATTR_SOFTWARE, SOFTWARE.to_vec());
        let bytes = m.encode(None, None, true);
        Binder { server, txid: m.txid, bytes, next_at: now, rto: RTO, sends: 0, done: false, mapped: None }
    }
}

// MARK: TURN client

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TurnState {
    Allocating,
    Allocated { relay: SocketAddr, mapped: Option<SocketAddr> },
    Failed(String),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TxnKind { Allocate, Refresh(u32), Permission(IpAddr), ChannelBind(SocketAddr, u16) }

struct Txn { kind: TxnKind, txid: [u8; 12], bytes: Vec<u8>, next_at: Instant, rto: Duration, sends: u32 }

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Grant { Wanted, Pending, Installed, Refused }

struct Perm { grant: Grant, refresh_at: Option<Instant> }
struct Chan { number: u16, grant: Grant, refresh_at: Option<Instant> }

pub struct TurnClient {
    pub server: SocketAddr,
    username: String,
    password: String,
    realm: Option<String>,
    nonce: Option<String>,
    key: Option<[u8; 16]>,
    hmac: HmacFn,
    pub state: TurnState,
    txns: Vec<Txn>,
    outbox: VecDeque<Vec<u8>>,
    permissions: HashMap<IpAddr, Perm>,
    channels: HashMap<SocketAddr, Chan>,
    by_number: HashMap<u16, SocketAddr>,
    next_channel: u16,
    refresh_at: Option<Instant>,
    auth_attempts: u32,
    /// Wire bytes of data sent through the allocation (ChannelData and Send indications).
    pub relayed_bytes_sent: u64,
}

impl TurnClient {
    /// Starts the allocation: the first Allocate goes out unauthenticated and draws a 401.
    pub fn new(server: SocketAddr, username: String, password: String, hmac: HmacFn, now: Instant) -> Self {
        let mut c = TurnClient {
            server, username, password, realm: None, nonce: None, key: None, hmac,
            state: TurnState::Allocating, txns: Vec::new(), outbox: VecDeque::new(),
            permissions: HashMap::new(), channels: HashMap::new(), by_number: HashMap::new(),
            next_channel: 0x4000, refresh_at: None, auth_attempts: 0, relayed_bytes_sent: 0,
        };
        c.request(TxnKind::Allocate, now);
        c
    }

    pub fn relay(&self) -> Option<SocketAddr> {
        match self.state { TurnState::Allocated { relay, .. } => Some(relay), _ => None }
    }
    pub fn mapped(&self) -> Option<SocketAddr> {
        match self.state { TurnState::Allocated { mapped, .. } => mapped, _ => None }
    }
    pub fn is_settled(&self) -> bool { !matches!(self.state, TurnState::Allocating) }

    fn build(&self, kind: TxnKind) -> Message {
        let mut m = Message::request(match kind {
            TxnKind::Allocate => stun::ALLOCATE,
            TxnKind::Refresh(_) => stun::REFRESH,
            TxnKind::Permission(_) => stun::CREATE_PERMISSION,
            TxnKind::ChannelBind(..) => stun::CHANNEL_BIND,
        });
        match kind {
            TxnKind::Allocate => {
                m.add(stun::ATTR_REQUESTED_TRANSPORT, vec![17, 0, 0, 0]);
                m.add(stun::ATTR_LIFETIME, ALLOCATION_LIFETIME.to_be_bytes().to_vec());
            }
            TxnKind::Refresh(lifetime) => { m.add(stun::ATTR_LIFETIME, lifetime.to_be_bytes().to_vec()); }
            TxnKind::Permission(ip) => { m.add_xor_address(stun::ATTR_XOR_PEER_ADDRESS, SocketAddr::new(ip, 0)); }
            TxnKind::ChannelBind(peer, number) => {
                m.add(stun::ATTR_CHANNEL_NUMBER, vec![(number >> 8) as u8, number as u8, 0, 0]);
                m.add_xor_address(stun::ATTR_XOR_PEER_ADDRESS, peer);
            }
        }
        if self.key.is_some() {
            m.add(stun::ATTR_USERNAME, self.username.as_bytes().to_vec());
            m.add(stun::ATTR_REALM, self.realm.clone().unwrap_or_default().into_bytes());
            m.add(stun::ATTR_NONCE, self.nonce.clone().unwrap_or_default().into_bytes());
        }
        m.add(stun::ATTR_SOFTWARE, SOFTWARE.to_vec());
        m
    }

    fn request(&mut self, kind: TxnKind, now: Instant) {
        let m = self.build(kind);
        let hmac: &dyn Fn(&[u8], &[&[u8]]) -> [u8; 20] = &*self.hmac;
        let bytes = m.encode(self.key.as_ref().map(|k| &k[..]), Some(hmac), true);
        self.outbox.push_back(bytes.clone());
        self.txns.retain(|t| t.kind != kind);
        self.txns.push(Txn { kind, txid: m.txid, bytes, next_at: now + RTO, rto: RTO, sends: 1 });
    }

    /// Datagrams for the TURN server.
    pub fn poll_transmit(&mut self) -> Option<Vec<u8>> { self.outbox.pop_front() }

    pub fn next_timeout(&self) -> Option<Instant> {
        let mut at = self.txns.iter().map(|t| t.next_at).min();
        let mut consider = |x: Option<Instant>| if let Some(x) = x { at = Some(at.map_or(x, |a| a.min(x))) };
        consider(self.refresh_at);
        for p in self.permissions.values() { if p.grant == Grant::Installed { consider(p.refresh_at) } }
        for c in self.channels.values() { if c.grant == Grant::Installed { consider(c.refresh_at) } }
        at
    }

    pub fn handle_timeout(&mut self, now: Instant) {
        let mut give_up = Vec::new();
        for t in self.txns.iter_mut() {
            if t.next_at > now { continue; }
            if t.sends >= MAX_SENDS { give_up.push(t.kind); continue; }
            self.outbox.push_back(t.bytes.clone());
            t.sends += 1;
            t.rto *= 2;
            t.next_at = now + t.rto;
        }
        for kind in give_up {
            self.txns.retain(|t| t.kind != kind);
            self.failed(kind, "timed out".into());
        }
        if self.relay().is_some() {
            if self.refresh_at.is_some_and(|at| at <= now) {
                self.refresh_at = None;
                self.request(TxnKind::Refresh(ALLOCATION_LIFETIME), now);
            }
            let due: Vec<IpAddr> = self.permissions.iter().filter(|(_, p)| p.grant == Grant::Installed && p.refresh_at.is_some_and(|at| at <= now)).map(|(ip, _)| *ip).collect();
            for ip in due {
                if let Some(p) = self.permissions.get_mut(&ip) { p.refresh_at = None; }
                self.request(TxnKind::Permission(ip), now);
            }
            let due: Vec<(SocketAddr, u16)> = self.channels.iter().filter(|(_, c)| c.grant == Grant::Installed && c.refresh_at.is_some_and(|at| at <= now)).map(|(a, c)| (*a, c.number)).collect();
            for (peer, number) in due {
                if let Some(c) = self.channels.get_mut(&peer) { c.refresh_at = None; }
                self.request(TxnKind::ChannelBind(peer, number), now);
            }
        }
    }

    fn failed(&mut self, kind: TxnKind, why: String) {
        match kind {
            TxnKind::Allocate => self.state = TurnState::Failed(why),
            TxnKind::Refresh(0) => {}
            TxnKind::Refresh(_) => self.state = TurnState::Failed(format!("refresh {why}")),
            TxnKind::Permission(ip) => { if let Some(p) = self.permissions.get_mut(&ip) { p.grant = Grant::Refused; } }
            TxnKind::ChannelBind(peer, _) => { if let Some(c) = self.channels.get_mut(&peer) { c.grant = Grant::Refused; } }
        }
    }

    /// A STUN message from the server. True when it answered one of our requests.
    pub fn handle_response(&mut self, bytes: &[u8], now: Instant) -> bool {
        let Some(m) = Message::decode(bytes) else { return false };
        if m.class != stun::SUCCESS && m.class != stun::ERROR { return false; }
        let Some(index) = self.txns.iter().position(|t| t.txid == m.txid) else { return false };
        // A response to an authenticated request must carry valid integrity; otherwise it is
        // not from the server we share the key with. Leave the request to retransmit.
        if let Some(key) = self.key {
            let hmac: &dyn Fn(&[u8], &[&[u8]]) -> [u8; 20] = &*self.hmac;
            let is_challenge = m.class == stun::ERROR && matches!(m.error_code(), Some((401, _)) | Some((438, _)));
            if !is_challenge && m.attr(stun::ATTR_MESSAGE_INTEGRITY).is_some() && !stun::verify(bytes, &key, hmac) {
                return true;
            }
        }
        let txn = self.txns.remove(index);
        if m.class == stun::SUCCESS {
            self.succeeded(txn.kind, &m, now);
            return true;
        }
        let (code, reason) = m.error_code().unwrap_or((0, String::new()));
        match code {
            401 | 438 if self.auth_attempts < 3 => {
                // 401: the first round (or new credentials); 438: the nonce went stale.
                if let Some(realm) = m.string(stun::ATTR_REALM) { self.realm = Some(realm); }
                if let Some(nonce) = m.string(stun::ATTR_NONCE) { self.nonce = Some(nonce); }
                if code == 401 { self.auth_attempts += 1; }
                if self.realm.is_none() || self.nonce.is_none() {
                    self.failed(txn.kind, format!("{code} without realm or nonce"));
                    return true;
                }
                self.key = Some(stun::long_term_key(&self.username, self.realm.as_deref().unwrap_or(""), &self.password));
                self.request(txn.kind, now);
            }
            _ => self.failed(txn.kind, format!("{code} {reason}")),
        }
        true
    }

    fn succeeded(&mut self, kind: TxnKind, m: &Message, now: Instant) {
        match kind {
            TxnKind::Allocate => {
                let Some(relay) = m.xor_address(stun::ATTR_XOR_RELAYED_ADDRESS) else {
                    self.state = TurnState::Failed("no relayed address".into());
                    return;
                };
                let mapped = m.xor_address(stun::ATTR_XOR_MAPPED_ADDRESS);
                self.state = TurnState::Allocated { relay, mapped };
                let lifetime = m.u32(stun::ATTR_LIFETIME).unwrap_or(ALLOCATION_LIFETIME);
                self.refresh_at = Some(now + refresh_after(lifetime));
                let wanted: Vec<IpAddr> = self.permissions.iter().filter(|(_, p)| p.grant == Grant::Wanted).map(|(ip, _)| *ip).collect();
                for ip in wanted { self.ask_permission(ip, now); }
                let wanted: Vec<(SocketAddr, u16)> = self.channels.iter().filter(|(_, c)| c.grant == Grant::Wanted).map(|(a, c)| (*a, c.number)).collect();
                for (peer, number) in wanted {
                    if let Some(c) = self.channels.get_mut(&peer) { c.grant = Grant::Pending; }
                    self.request(TxnKind::ChannelBind(peer, number), now);
                }
            }
            TxnKind::Refresh(0) => {}
            TxnKind::Refresh(_) => {
                let lifetime = m.u32(stun::ATTR_LIFETIME).unwrap_or(ALLOCATION_LIFETIME);
                self.refresh_at = Some(now + refresh_after(lifetime));
            }
            TxnKind::Permission(ip) => {
                if let Some(p) = self.permissions.get_mut(&ip) { p.grant = Grant::Installed; p.refresh_at = Some(now + PERMISSION_REFRESH); }
            }
            TxnKind::ChannelBind(peer, _) => {
                if let Some(c) = self.channels.get_mut(&peer) { c.grant = Grant::Installed; c.refresh_at = Some(now + CHANNEL_REFRESH); }
                // A channel binding also installs (and refreshes) the permission for its IP.
                if let Some(p) = self.permissions.get_mut(&peer.ip()) {
                    if p.grant != Grant::Installed { p.grant = Grant::Installed; p.refresh_at = Some(now + PERMISSION_REFRESH); }
                }
            }
        }
    }

    fn ask_permission(&mut self, ip: IpAddr, now: Instant) {
        if let Some(p) = self.permissions.get_mut(&ip) { p.grant = Grant::Pending; }
        self.request(TxnKind::Permission(ip), now);
    }

    /// Lets traffic from `ip` reach the allocation. Asked once per IP; refreshed while in use.
    pub fn add_permission(&mut self, ip: IpAddr, now: Instant) {
        if self.permissions.contains_key(&ip) { return; }
        self.permissions.insert(ip, Perm { grant: Grant::Wanted, refresh_at: None });
        if self.relay().is_some() { self.ask_permission(ip, now); }
    }

    /// Wraps a datagram for `peer`: ChannelData once the channel is bound, a Send indication
    /// until then. The first datagram to a peer asks for its permission and its channel.
    pub fn wrap(&mut self, peer: SocketAddr, data: &[u8], now: Instant) -> Vec<u8> {
        self.add_permission(peer.ip(), now);
        let channel = self.channels.get(&peer).map(|c| (c.number, c.grant));
        let out = match channel {
            Some((number, Grant::Installed)) => stun::channel_data(number, data),
            _ => {
                if channel.is_none() && self.next_channel <= 0x4FFF {
                    let number = self.next_channel;
                    self.next_channel += 1;
                    let allocated = self.relay().is_some();
                    self.channels.insert(peer, Chan { number, grant: if allocated { Grant::Pending } else { Grant::Wanted }, refresh_at: None });
                    self.by_number.insert(number, peer);
                    if allocated { self.request(TxnKind::ChannelBind(peer, number), now); }
                }
                let mut m = Message::new(stun::SEND, stun::INDICATION, stun::new_txid());
                m.add_xor_address(stun::ATTR_XOR_PEER_ADDRESS, peer);
                m.add(stun::ATTR_DATA, data.to_vec());
                m.encode(None, None, false)
            }
        };
        self.relayed_bytes_sent += out.len() as u64;
        out
    }

    /// Unwraps ChannelData or a Data indication into (peer, datagram).
    pub fn unwrap(&self, bytes: &[u8]) -> Option<(SocketAddr, Vec<u8>)> {
        if let Some((number, data)) = stun::parse_channel_data(bytes) {
            return self.by_number.get(&number).map(|peer| (*peer, data.to_vec()));
        }
        let m = Message::decode(bytes)?;
        if m.method != stun::DATA || m.class != stun::INDICATION { return None; }
        Some((m.xor_address(stun::ATTR_XOR_PEER_ADDRESS)?, m.attr(stun::ATTR_DATA)?.to_vec()))
    }

    /// A Refresh with lifetime 0, which frees the allocation at once instead of in 10 minutes.
    pub fn deallocate(&mut self, now: Instant) -> Option<Vec<u8>> {
        self.relay()?;
        self.request(TxnKind::Refresh(0), now);
        self.outbox.pop_back()
    }
}

fn refresh_after(lifetime: u32) -> Duration {
    let l = lifetime.max(2) as u64;
    Duration::from_secs(if l > 120 { l - 60 } else { l / 2 })
}

// MARK: Gathering

/// What the socket loop does with a datagram that came from one of the servers.
pub enum Incoming {
    /// Not from a server, or not a message for us: hand it to str0m as usual.
    NotOurs,
    /// A server response, now handled.
    Consumed,
    /// Data relayed from `peer` that arrived at our relay address.
    Relayed { peer: SocketAddr, relay: SocketAddr, data: Vec<u8> },
}

struct Resolved { url: ServerUrl, addr: SocketAddr }

/// The gathering and relay state of one peer.
pub struct Gatherer {
    local: SocketAddr,
    relay_only: bool,
    hmac: std::sync::Arc<dyn Fn(&[u8], &[&[u8]]) -> [u8; 20] + Send + Sync>,
    resolved: Option<mpsc::Receiver<Resolved>>,
    binders: Vec<Binder>,
    turn: Option<TurnClient>,
    turn_queue: VecDeque<(SocketAddr, String, String)>,
    deadline: Instant,
    gathered: bool,
    candidates: Vec<(Kind, SocketAddr)>,
    fresh: Vec<(Kind, SocketAddr)>,
    remote_ips: HashSet<IpAddr>,
    servers: HashSet<SocketAddr>,
}

impl Gatherer {
    /// Starts resolving the servers' names on short-lived threads (DNS blocks) and gathers
    /// as answers come in. `local` is the socket's address, and the host candidate.
    pub fn start(servers: Vec<ServerUrl>, local: SocketAddr, relay_only: bool, hmac: std::sync::Arc<dyn Fn(&[u8], &[&[u8]]) -> [u8; 20] + Send + Sync>, now: Instant) -> Self {
        let (tx, rx) = mpsc::channel();
        for url in servers {
            let tx = tx.clone();
            let want_v4 = local.is_ipv4();
            let _ = std::thread::Builder::new().name("phoros-resolve".into()).spawn(move || {
                let (host, port) = match &url { ServerUrl::Stun { host, port } | ServerUrl::Turn { host, port, .. } => (host.clone(), *port) };
                let found = (host.as_str(), port).to_socket_addrs().ok().and_then(|mut it| it.find(|a| a.is_ipv4() == want_v4));
                if let Some(addr) = found { let _ = tx.send(Resolved { url, addr }); }
            });
        }
        drop(tx);
        let candidates = if relay_only { Vec::new() } else { vec![(Kind::Host, local)] };
        Gatherer {
            local, relay_only, hmac, resolved: Some(rx), binders: Vec::new(), turn: None, turn_queue: VecDeque::new(),
            deadline: now + GATHER_BUDGET, gathered: false, candidates, fresh: Vec::new(),
            remote_ips: HashSet::new(), servers: HashSet::new(),
        }
    }

    pub fn relay(&self) -> Option<SocketAddr> { self.turn.as_ref().and_then(|t| t.relay()) }
    pub fn turn(&self) -> Option<&TurnClient> { self.turn.as_ref() }
    pub fn relay_only(&self) -> bool { self.relay_only }
    pub fn relayed_bytes_sent(&self) -> u64 { self.turn.as_ref().map_or(0, |t| t.relayed_bytes_sent) }
    pub fn has_srflx(&self) -> bool { self.candidates.iter().any(|(k, _)| *k == Kind::Srflx) }

    /// Every local candidate so far, host first.
    pub fn candidates(&self) -> &[(Kind, SocketAddr)] { &self.candidates }

    /// Candidates found since the last call, for str0m.
    pub fn take_fresh(&mut self) -> Vec<(Kind, SocketAddr)> { std::mem::take(&mut self.fresh) }

    /// True exactly once, when gathering finishes (everything answered, or the budget ran out).
    pub fn take_gathered(&mut self, now: Instant) -> bool {
        if self.gathered { return false; }
        let resolving = self.resolved.is_some();
        let binding = self.binders.iter().any(|b| !b.done);
        let allocating = self.turn.as_ref().is_some_and(|t| !t.is_settled()) || !self.turn_queue.is_empty();
        if now >= self.deadline || (!resolving && !binding && !allocating) {
            self.gathered = true;
            return true;
        }
        false
    }

    pub fn add_remote_ip(&mut self, ip: IpAddr, now: Instant) {
        if !self.remote_ips.insert(ip) { return; }
        if let Some(t) = self.turn.as_mut() { t.add_permission(ip, now); }
    }

    fn add_candidate(&mut self, kind: Kind, addr: SocketAddr) {
        if self.relay_only && kind != Kind::Relay { return; }
        if addr == self.local || self.candidates.iter().any(|(_, a)| *a == addr) { return; }
        self.candidates.push((kind, addr));
        self.fresh.push((kind, addr));
    }

    fn start_turn(&mut self, now: Instant) {
        while self.turn.as_ref().map_or(true, |t| matches!(t.state, TurnState::Failed(_))) {
            let Some((addr, user, pass)) = self.turn_queue.pop_front() else { return };
            let hmac = self.hmac.clone();
            let mut client = TurnClient::new(addr, user, pass, Box::new(move |k: &[u8], d: &[&[u8]]| hmac(k, d)), now);
            for ip in &self.remote_ips { client.add_permission(*ip, now); }
            self.turn = Some(client);
        }
    }

    /// Advances timers and collects what to send: (bytes, server address).
    pub fn poll(&mut self, now: Instant) -> Vec<(Vec<u8>, SocketAddr)> {
        if let Some(rx) = &self.resolved {
            loop {
                match rx.try_recv() {
                    Ok(Resolved { url, addr }) => {
                        self.servers.insert(addr);
                        match url {
                            ServerUrl::Stun { .. } => {
                                if !self.relay_only && !self.binders.iter().any(|b| b.server == addr) { self.binders.push(Binder::new(addr, now)); }
                            }
                            ServerUrl::Turn { username, password, .. } => self.turn_queue.push_back((addr, username, password)),
                        }
                    }
                    Err(mpsc::TryRecvError::Empty) => break,
                    Err(mpsc::TryRecvError::Disconnected) => { self.resolved = None; break; }
                }
            }
        }
        self.start_turn(now);
        let mut out = Vec::new();
        for b in self.binders.iter_mut().filter(|b| !b.done) {
            if b.next_at > now { continue; }
            if b.sends >= MAX_SENDS { b.done = true; continue; }
            out.push((b.bytes.clone(), b.server));
            if b.sends > 0 { b.rto *= 2; }
            b.sends += 1;
            b.next_at = now + b.rto;
        }
        if let Some(t) = self.turn.as_mut() {
            t.handle_timeout(now);
            while let Some(bytes) = t.poll_transmit() { out.push((bytes, t.server)); }
        }
        self.start_turn(now);
        if let Some(t) = self.turn.as_mut() {
            while let Some(bytes) = t.poll_transmit() { out.push((bytes, t.server)); }
        }
        self.collect();
        out
    }

    fn collect(&mut self) {
        if let Some((relay, mapped)) = self.turn.as_ref().and_then(|t| t.relay().map(|r| (r, t.mapped()))) {
            // the other TURN entries were failover; one allocation is enough
            self.turn_queue.clear();
            if let Some(m) = mapped { self.add_candidate(Kind::Srflx, m); }
            self.add_candidate(Kind::Relay, relay);
        }
        let mapped: Vec<SocketAddr> = self.binders.iter().filter_map(|b| b.mapped).collect();
        for m in mapped { self.add_candidate(Kind::Srflx, m); }
    }

    pub fn next_timeout(&self) -> Option<Instant> {
        let mut at: Option<Instant> = None;
        let mut consider = |x: Instant| at = Some(at.map_or(x, |a: Instant| a.min(x)));
        for b in self.binders.iter().filter(|b| !b.done) { consider(b.next_at); }
        if let Some(t) = self.turn.as_ref().and_then(|t| t.next_timeout()) { consider(t); }
        if !self.gathered { consider(self.deadline); }
        if self.resolved.is_some() { consider(Instant::now() + Duration::from_millis(10)); }
        at
    }

    pub fn is_server(&self, addr: SocketAddr) -> bool { self.servers.contains(&addr) }

    /// A datagram from `from`. Server responses are consumed, relayed data is unwrapped.
    pub fn handle_incoming(&mut self, from: SocketAddr, bytes: &[u8], now: Instant) -> Incoming {
        if !self.servers.contains(&from) { return Incoming::NotOurs; }
        if stun::is_stun(bytes) {
            if let Some(m) = Message::decode(bytes) {
                if let Some(b) = self.binders.iter_mut().find(|b| b.txid == m.txid && b.server == from) {
                    if m.class == stun::SUCCESS { b.mapped = m.mapped_address(); }
                    b.done = true;
                    self.collect();
                    return Incoming::Consumed;
                }
            }
        }
        if let Some(t) = self.turn.as_mut().filter(|t| t.server == from) {
            if stun::is_stun(bytes) && t.handle_response(bytes, now) {
                self.collect();
                return Incoming::Consumed;
            }
            if let (Some(relay), Some((peer, data))) = (t.relay(), t.unwrap(bytes)) {
                return Incoming::Relayed { peer, relay, data };
            }
            return Incoming::Consumed;
        }
        Incoming::NotOurs
    }

    /// Wraps a datagram that str0m sends from the relay candidate: (bytes, TURN server).
    pub fn wrap(&mut self, to: SocketAddr, bytes: &[u8], now: Instant) -> Option<(Vec<u8>, SocketAddr)> {
        let t = self.turn.as_mut()?;
        t.relay()?;
        let wrapped = t.wrap(to, bytes, now);
        let server = t.server;
        Some((wrapped, server))
    }

    /// What to send on the way out: frees the allocation.
    pub fn close(&mut self, now: Instant) -> Option<(Vec<u8>, SocketAddr)> {
        let t = self.turn.as_mut()?;
        let server = t.server;
        t.deallocate(now).map(|b| (b, server))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hmac() -> HmacFn {
        let p = crate::peer::sha1_hmac_provider();
        Box::new(move |k: &[u8], d: &[&[u8]]| p.sha1_hmac(k, d))
    }

    #[test]
    fn parses_cloudflare_ice_servers() {
        let json = r#"{"iceServers":[{"urls":["stun:stun.cloudflare.com:3478","turn:turn.cloudflare.com:3478?transport=udp","turn:turn.cloudflare.com:3478?transport=tcp","turns:turn.cloudflare.com:5349?transport=tcp"],"username":"u1","credential":"c1"}]}"#;
        let servers = parse_ice_servers(json).unwrap();
        assert_eq!(servers.len(), 1);
        let urls = server_urls(&servers);
        assert_eq!(urls, vec![
            ServerUrl::Stun { host: "stun.cloudflare.com".into(), port: 3478 },
            ServerUrl::Turn { host: "turn.cloudflare.com".into(), port: 3478, username: "u1".into(), password: "c1".into() },
        ]);
        let plain = parse_ice_servers(r#"[{"urls":"stun:stun.l.google.com"},{"urls":["turn:[2001:db8::1]:3479"],"username":"a","credential":"b"}]"#).unwrap();
        assert_eq!(server_urls(&plain), vec![
            ServerUrl::Stun { host: "stun.l.google.com".into(), port: 3478 },
            ServerUrl::Turn { host: "2001:db8::1".into(), port: 3479, username: "a".into(), password: "b".into() },
        ]);
        // TURN without credentials is unusable, and skipped
        assert!(server_urls(&parse_ice_servers(r#"[{"urls":["turn:x:1"]}]"#).unwrap()).is_empty());
        assert!(parse_ice_servers("{").is_err());
        assert!(parse_ice_servers("[]").unwrap().is_empty());
    }

    #[test]
    fn parses_candidate_lines() {
        assert_eq!(parse_candidate("relay 203.0.113.5:49152"), Some((Kind::Relay, "203.0.113.5:49152".parse().unwrap())));
        assert_eq!(parse_candidate("srflx [2001:db8::2]:7"), Some((Kind::Srflx, "[2001:db8::2]:7".parse().unwrap())));
        assert_eq!(parse_candidate("tcp 1.2.3.4:5"), None);
        assert_eq!(parse_candidate("host nope"), None);
    }

    /// A scripted server: the client's Allocate draws a 401, the authenticated one succeeds,
    /// then permission, channel, data both ways, refresh and deallocation.
    #[test]
    fn allocate_with_401_round_permission_channel_and_data() {
        let server: SocketAddr = "198.51.100.1:3478".parse().unwrap();
        let t0 = Instant::now();
        let mut c = TurnClient::new(server, "user".into(), "pass".into(), hmac(), t0);
        let first = Message::decode(&c.poll_transmit().unwrap()).unwrap();
        assert_eq!((first.method, first.class), (stun::ALLOCATE, stun::REQUEST));
        assert!(first.attr(stun::ATTR_MESSAGE_INTEGRITY).is_none());
        assert_eq!(first.attr(stun::ATTR_REQUESTED_TRANSPORT), Some(&[17u8, 0, 0, 0][..]));

        let mut challenge = Message::new(stun::ALLOCATE, stun::ERROR, first.txid);
        challenge.add(stun::ATTR_ERROR_CODE, vec![0, 0, 4, 1]);
        challenge.add(stun::ATTR_REALM, b"example.org".to_vec());
        challenge.add(stun::ATTR_NONCE, b"n0nce".to_vec());
        assert!(c.handle_response(&challenge.encode(None, None, true), t0));

        let auth_bytes = c.poll_transmit().unwrap();
        let auth = Message::decode(&auth_bytes).unwrap();
        let key = stun::long_term_key("user", "example.org", "pass");
        let h = hmac();
        assert!(stun::verify(&auth_bytes, &key, &*h));
        assert_eq!(auth.string(stun::ATTR_USERNAME).as_deref(), Some("user"));
        assert_eq!(auth.string(stun::ATTR_NONCE).as_deref(), Some("n0nce"));

        let relay: SocketAddr = "198.51.100.1:50000".parse().unwrap();
        let mapped: SocketAddr = "203.0.113.7:61000".parse().unwrap();
        let mut ok = Message::new(stun::ALLOCATE, stun::SUCCESS, auth.txid);
        ok.add_xor_address(stun::ATTR_XOR_RELAYED_ADDRESS, relay);
        ok.add_xor_address(stun::ATTR_XOR_MAPPED_ADDRESS, mapped);
        ok.add(stun::ATTR_LIFETIME, 600u32.to_be_bytes().to_vec());
        // a forged success (wrong key) is ignored
        let forged = ok.encode(Some(b"wrong"), Some(&*h), true);
        assert!(c.handle_response(&forged, t0));
        assert_eq!(c.state, TurnState::Allocating);
        assert!(c.handle_response(&ok.encode(Some(&key), Some(&*h), true), t0));
        assert_eq!(c.state, TurnState::Allocated { relay, mapped: Some(mapped) });

        // first datagram to a peer: Send indication, plus CreatePermission and ChannelBind
        let peer: SocketAddr = "192.0.2.50:4000".parse().unwrap();
        let wrapped = c.wrap(peer, b"check", t0);
        let ind = Message::decode(&wrapped).unwrap();
        assert_eq!((ind.method, ind.class), (stun::SEND, stun::INDICATION));
        assert_eq!(ind.xor_address(stun::ATTR_XOR_PEER_ADDRESS), Some(peer));
        assert_eq!(ind.attr(stun::ATTR_DATA), Some(&b"check"[..]));
        let mut reqs = Vec::new();
        while let Some(b) = c.poll_transmit() { reqs.push(Message::decode(&b).unwrap()); }
        let perm = reqs.iter().find(|m| m.method == stun::CREATE_PERMISSION).expect("permission asked");
        assert_eq!(perm.xor_address(stun::ATTR_XOR_PEER_ADDRESS).map(|a| a.ip()), Some(peer.ip()));
        let bind = reqs.iter().find(|m| m.method == stun::CHANNEL_BIND).expect("channel asked");
        let number = u16::from_be_bytes([bind.attr(stun::ATTR_CHANNEL_NUMBER).unwrap()[0], bind.attr(stun::ATTR_CHANNEL_NUMBER).unwrap()[1]]);
        assert_eq!(number, 0x4000);
        for m in [perm, bind] {
            let reply = Message::new(m.method, stun::SUCCESS, m.txid);
            assert!(c.handle_response(&reply.encode(Some(&key), Some(&*h), true), t0));
        }
        // after the bind: ChannelData both ways
        let cd = c.wrap(peer, b"media", t0);
        assert_eq!(stun::parse_channel_data(&cd), Some((0x4000, &b"media"[..])));
        assert_eq!(c.unwrap(&stun::channel_data(0x4000, b"back")), Some((peer, b"back".to_vec())));
        let mut data = Message::new(stun::DATA, stun::INDICATION, [1; 12]);
        data.add_xor_address(stun::ATTR_XOR_PEER_ADDRESS, peer);
        data.add(stun::ATTR_DATA, b"ind".to_vec());
        assert_eq!(c.unwrap(&data.encode(None, None, false)), Some((peer, b"ind".to_vec())));
        assert_eq!(c.relayed_bytes_sent, (wrapped.len() + cd.len()) as u64);

        // refreshes: allocation at 540 s, permission at 240 s, channel at 540 s
        c.handle_timeout(t0 + Duration::from_secs(241));
        let mut msgs = Vec::new();
        while let Some(b) = c.poll_transmit() { msgs.push(Message::decode(&b).unwrap()); }
        assert_eq!(msgs.iter().map(|m| m.method).collect::<Vec<_>>(), vec![stun::CREATE_PERMISSION]);
        let reply = Message::new(stun::CREATE_PERMISSION, stun::SUCCESS, msgs[0].txid);
        assert!(c.handle_response(&reply.encode(Some(&key), Some(&*h), true), t0 + Duration::from_secs(241)));
        c.handle_timeout(t0 + Duration::from_secs(541));
        let mut kinds = Vec::new();
        while let Some(b) = c.poll_transmit() { kinds.push(Message::decode(&b).unwrap().method); }
        kinds.sort();
        // the permission is due again too (refreshed at 241 s, every 240 s)
        assert_eq!(kinds, vec![stun::REFRESH, stun::CREATE_PERMISSION, stun::CHANNEL_BIND]);

        // a stale nonce on refresh: retried with the new nonce
        let refresh = c.txns.iter().find(|t| t.kind == TxnKind::Refresh(ALLOCATION_LIFETIME)).map(|t| t.txid).unwrap();
        let mut stale = Message::new(stun::REFRESH, stun::ERROR, refresh);
        stale.add(stun::ATTR_ERROR_CODE, vec![0, 0, 4, 38]);
        stale.add(stun::ATTR_NONCE, b"n2".to_vec());
        stale.add(stun::ATTR_REALM, b"example.org".to_vec());
        assert!(c.handle_response(&stale.encode(None, None, true), t0));
        let again = Message::decode(&c.poll_transmit().unwrap()).unwrap();
        assert_eq!((again.method, again.string(stun::ATTR_NONCE).as_deref()), (stun::REFRESH, Some("n2")));

        let bye = Message::decode(&c.deallocate(t0).unwrap()).unwrap();
        assert_eq!((bye.method, bye.u32(stun::ATTR_LIFETIME)), (stun::REFRESH, Some(0)));
    }

    #[test]
    fn allocate_times_out_and_fails() {
        let t0 = Instant::now();
        let mut c = TurnClient::new("198.51.100.1:3478".parse().unwrap(), "u".into(), "p".into(), hmac(), t0);
        let mut sends = 0;
        let mut t = t0;
        while c.state == TurnState::Allocating && t < t0 + Duration::from_secs(30) {
            while c.poll_transmit().is_some() { sends += 1; }
            t = c.next_timeout().unwrap();
            c.handle_timeout(t);
        }
        assert!(matches!(c.state, TurnState::Failed(_)));
        assert_eq!(sends, MAX_SENDS as usize);
    }

    #[test]
    fn wrong_credentials_fail_after_bounded_retries() {
        let t0 = Instant::now();
        let mut c = TurnClient::new("198.51.100.1:3478".parse().unwrap(), "u".into(), "p".into(), hmac(), t0);
        for _ in 0..10 {
            let Some(b) = c.poll_transmit() else { break };
            let m = Message::decode(&b).unwrap();
            let mut e = Message::new(stun::ALLOCATE, stun::ERROR, m.txid);
            e.add(stun::ATTR_ERROR_CODE, vec![0, 0, 4, 1]);
            e.add(stun::ATTR_REALM, b"r".to_vec());
            e.add(stun::ATTR_NONCE, b"n".to_vec());
            c.handle_response(&e.encode(None, None, true), t0);
        }
        assert!(matches!(c.state, TurnState::Failed(_)), "{:?}", c.state);
    }
}
