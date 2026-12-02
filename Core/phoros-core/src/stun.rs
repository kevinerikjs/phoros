//! STUN (RFC 8489) and the TURN (RFC 8656) messages the core's own socket needs: encode and
//! decode with MESSAGE-INTEGRITY (HMAC-SHA1) and FINGERPRINT (CRC-32), XOR addresses, TURN
//! ChannelData. str0m's ICE agent has its own STUN code for connectivity checks; this module
//! only talks to STUN and TURN servers (BEAM-154).

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};

pub const MAGIC_COOKIE: u32 = 0x2112_A442;

// Methods
pub const BINDING: u16 = 0x001;
pub const ALLOCATE: u16 = 0x003;
pub const REFRESH: u16 = 0x004;
pub const SEND: u16 = 0x006;
pub const DATA: u16 = 0x007;
pub const CREATE_PERMISSION: u16 = 0x008;
pub const CHANNEL_BIND: u16 = 0x009;

// Classes
pub const REQUEST: u8 = 0;
pub const INDICATION: u8 = 1;
pub const SUCCESS: u8 = 2;
pub const ERROR: u8 = 3;

// Attributes
pub const ATTR_MAPPED_ADDRESS: u16 = 0x0001;
pub const ATTR_USERNAME: u16 = 0x0006;
pub const ATTR_MESSAGE_INTEGRITY: u16 = 0x0008;
pub const ATTR_ERROR_CODE: u16 = 0x0009;
pub const ATTR_CHANNEL_NUMBER: u16 = 0x000C;
pub const ATTR_LIFETIME: u16 = 0x000D;
pub const ATTR_XOR_PEER_ADDRESS: u16 = 0x0012;
pub const ATTR_DATA: u16 = 0x0013;
pub const ATTR_REALM: u16 = 0x0014;
pub const ATTR_NONCE: u16 = 0x0015;
pub const ATTR_XOR_RELAYED_ADDRESS: u16 = 0x0016;
pub const ATTR_REQUESTED_TRANSPORT: u16 = 0x0019;
pub const ATTR_XOR_MAPPED_ADDRESS: u16 = 0x0020;
pub const ATTR_SOFTWARE: u16 = 0x8022;
pub const ATTR_FINGERPRINT: u16 = 0x8028;

const FINGERPRINT_XOR: u32 = 0x5354_554E;

/// HMAC-SHA1 over the concatenation of `payloads`, from the peer's crypto provider
/// (CryptoKit on Apple platforms, pure Rust elsewhere).
pub type Hmac<'a> = &'a dyn Fn(&[u8], &[&[u8]]) -> [u8; 20];

/// One STUN message. Attributes keep their order and raw values.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Message {
    pub method: u16,
    pub class: u8,
    pub txid: [u8; 12],
    pub attrs: Vec<(u16, Vec<u8>)>,
}

/// The 14-bit message type: method bits M0..M11 interleaved with class bits C0 and C1.
pub fn message_type(method: u16, class: u8) -> u16 {
    let m = method & 0x0FFF;
    let c = class as u16;
    (m & 0x000F) | ((m & 0x0070) << 1) | ((m & 0x0F80) << 2) | ((c & 1) << 4) | ((c & 2) << 7)
}

fn split_type(t: u16) -> (u16, u8) {
    let method = (t & 0x000F) | ((t >> 1) & 0x0070) | ((t >> 2) & 0x0F80);
    let class = (((t >> 4) & 1) | ((t >> 7) & 2)) as u8;
    (method, class)
}

/// True when `b` looks like a STUN message: top two bits zero and the magic cookie.
pub fn is_stun(b: &[u8]) -> bool {
    b.len() >= 20 && b[0] & 0xC0 == 0 && u32::from_be_bytes([b[4], b[5], b[6], b[7]]) == MAGIC_COOKIE
}

/// True when `b` looks like TURN ChannelData: the first two bits are 01.
pub fn is_channel_data(b: &[u8]) -> bool {
    b.len() >= 4 && b[0] & 0xC0 == 0x40
}

/// A fresh random transaction id. Not cryptographic: it matches responses to requests, and
/// the long-term credential MESSAGE-INTEGRITY is what authenticates a TURN response.
pub fn new_txid() -> [u8; 12] {
    use std::collections::hash_map::RandomState;
    use std::hash::{BuildHasher, Hasher};
    let mut out = [0u8; 12];
    let mut h = RandomState::new().build_hasher();
    h.write_u128(std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0));
    let a = h.finish();
    h.write_u64(a ^ 0x9E37_79B9_7F4A_7C15);
    let b = h.finish();
    out[..8].copy_from_slice(&a.to_le_bytes());
    out[8..].copy_from_slice(&b.to_le_bytes()[..4]);
    out
}

impl Message {
    pub fn new(method: u16, class: u8, txid: [u8; 12]) -> Self {
        Self { method, class, txid, attrs: Vec::new() }
    }

    pub fn request(method: u16) -> Self { Self::new(method, REQUEST, new_txid()) }

    pub fn add(&mut self, attr: u16, value: Vec<u8>) -> &mut Self {
        self.attrs.push((attr, value));
        self
    }

    pub fn attr(&self, attr: u16) -> Option<&[u8]> {
        self.attrs.iter().find(|(t, _)| *t == attr).map(|(_, v)| v.as_slice())
    }

    pub fn add_xor_address(&mut self, attr: u16, addr: SocketAddr) -> &mut Self {
        let v = xor_address(addr, &self.txid);
        self.add(attr, v)
    }

    pub fn xor_address(&self, attr: u16) -> Option<SocketAddr> {
        self.attr(attr).and_then(|v| parse_xor_address(v, &self.txid))
    }

    /// MAPPED-ADDRESS, the pre-RFC 5389 form some servers still send alone.
    pub fn mapped_address(&self) -> Option<SocketAddr> {
        self.xor_address(ATTR_XOR_MAPPED_ADDRESS).or_else(|| self.attr(ATTR_MAPPED_ADDRESS).and_then(parse_plain_address))
    }

    /// ERROR-CODE as a number (401, 438, …) and its reason phrase.
    pub fn error_code(&self) -> Option<(u16, String)> {
        let v = self.attr(ATTR_ERROR_CODE)?;
        if v.len() < 4 { return None; }
        let code = (v[2] & 0x07) as u16 * 100 + v[3] as u16;
        Some((code, String::from_utf8_lossy(&v[4..]).into_owned()))
    }

    pub fn string(&self, attr: u16) -> Option<String> {
        self.attr(attr).map(|v| String::from_utf8_lossy(v).into_owned())
    }

    pub fn u32(&self, attr: u16) -> Option<u32> {
        let v = self.attr(attr)?;
        (v.len() >= 4).then(|| u32::from_be_bytes([v[0], v[1], v[2], v[3]]))
    }

    /// Encodes the message. With `key`, MESSAGE-INTEGRITY is appended (HMAC-SHA1 over the
    /// message with the length already counting it); with `fingerprint`, FINGERPRINT last.
    pub fn encode(&self, key: Option<&[u8]>, hmac: Option<Hmac>, fingerprint: bool) -> Vec<u8> {
        seal(self.encode_attrs(), key, hmac, fingerprint)
    }

    /// Header and attributes, zero padded, with no integrity or fingerprint.
    pub fn encode_attrs(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(128);
        out.extend_from_slice(&message_type(self.method, self.class).to_be_bytes());
        out.extend_from_slice(&[0, 0]);
        out.extend_from_slice(&MAGIC_COOKIE.to_be_bytes());
        out.extend_from_slice(&self.txid);
        for (t, v) in &self.attrs {
            out.extend_from_slice(&t.to_be_bytes());
            out.extend_from_slice(&(v.len() as u16).to_be_bytes());
            out.extend_from_slice(v);
            while out.len() % 4 != 0 { out.push(0); }
        }
        fix_length(&mut out, 0);
        out
    }

    /// Decodes a message. Checks the header, the length and the attribute framing, and the
    /// FINGERPRINT when one is present. Integrity is checked separately with `verify`.
    pub fn decode(b: &[u8]) -> Option<Message> {
        if !is_stun(b) { return None; }
        let len = u16::from_be_bytes([b[2], b[3]]) as usize;
        if len % 4 != 0 || b.len() < 20 + len { return None; }
        let b = &b[..20 + len];
        let (method, class) = split_type(u16::from_be_bytes([b[0], b[1]]));
        let mut txid = [0u8; 12];
        txid.copy_from_slice(&b[8..20]);
        let mut attrs = Vec::new();
        let mut i = 20;
        while i + 4 <= b.len() {
            let t = u16::from_be_bytes([b[i], b[i + 1]]);
            let l = u16::from_be_bytes([b[i + 2], b[i + 3]]) as usize;
            if i + 4 + l > b.len() { return None; }
            if t == ATTR_FINGERPRINT {
                if l != 4 { return None; }
                let mut head = b[..i].to_vec();
                set_length(&mut head, i + 8 - 20);
                let want = crc32(&head) ^ FINGERPRINT_XOR;
                if u32::from_be_bytes([b[i + 4], b[i + 5], b[i + 6], b[i + 7]]) != want { return None; }
            }
            attrs.push((t, b[i + 4..i + 4 + l].to_vec()));
            i += 4 + ((l + 3) & !3);
        }
        Some(Message { method, class, txid, attrs })
    }
}

/// Appends MESSAGE-INTEGRITY (with `key`) and FINGERPRINT (with `fingerprint`) to an encoded
/// message, fixing up the length before each as RFC 8489 requires.
pub fn seal(mut out: Vec<u8>, key: Option<&[u8]>, hmac: Option<Hmac>, fingerprint: bool) -> Vec<u8> {
    if let (Some(key), Some(hmac)) = (key, hmac) {
        fix_length(&mut out, 24);
        let mac = hmac(key, &[&out]);
        out.extend_from_slice(&ATTR_MESSAGE_INTEGRITY.to_be_bytes());
        out.extend_from_slice(&20u16.to_be_bytes());
        out.extend_from_slice(&mac);
    }
    if fingerprint {
        fix_length(&mut out, 8);
        let crc = crc32(&out) ^ FINGERPRINT_XOR;
        out.extend_from_slice(&ATTR_FINGERPRINT.to_be_bytes());
        out.extend_from_slice(&4u16.to_be_bytes());
        out.extend_from_slice(&crc.to_be_bytes());
    }
    fix_length(&mut out, 0);
    out
}

/// Checks MESSAGE-INTEGRITY of the raw message `b` with `key`. False when it is absent.
pub fn verify(b: &[u8], key: &[u8], hmac: Hmac) -> bool {
    if !is_stun(b) { return false; }
    let len = u16::from_be_bytes([b[2], b[3]]) as usize;
    if b.len() < 20 + len { return false; }
    let mut i = 20;
    while i + 4 <= 20 + len {
        let t = u16::from_be_bytes([b[i], b[i + 1]]);
        let l = u16::from_be_bytes([b[i + 2], b[i + 3]]) as usize;
        if t == ATTR_MESSAGE_INTEGRITY {
            if l != 20 || i + 24 > b.len() { return false; }
            let mut head = b[..i].to_vec();
            set_length(&mut head, i + 24 - 20);
            let mac = hmac(key, &[&head]);
            return constant_eq(&mac, &b[i + 4..i + 24]);
        }
        i += 4 + ((l + 3) & !3);
    }
    false
}

fn constant_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

/// Sets the header length to what follows the header now, plus `extra` bytes still to come.
fn fix_length(out: &mut [u8], extra: usize) {
    let len = out.len() - 20 + extra;
    set_length(out, len);
}

fn set_length(out: &mut [u8], len: usize) {
    out[2..4].copy_from_slice(&(len as u16).to_be_bytes());
}

/// The long-term credential key: MD5(username ":" realm ":" password) (RFC 8489 9.2.2).
pub fn long_term_key(username: &str, realm: &str, password: &str) -> [u8; 16] {
    md5(format!("{username}:{realm}:{password}").as_bytes())
}

pub fn xor_address(addr: SocketAddr, txid: &[u8; 12]) -> Vec<u8> {
    let port = addr.port() ^ (MAGIC_COOKIE >> 16) as u16;
    let mut v = vec![0u8];
    match addr.ip() {
        IpAddr::V4(ip) => {
            v.push(1);
            v.extend_from_slice(&port.to_be_bytes());
            let x = u32::from(ip) ^ MAGIC_COOKIE;
            v.extend_from_slice(&x.to_be_bytes());
        }
        IpAddr::V6(ip) => {
            v.push(2);
            v.extend_from_slice(&port.to_be_bytes());
            let mut mask = [0u8; 16];
            mask[..4].copy_from_slice(&MAGIC_COOKIE.to_be_bytes());
            mask[4..].copy_from_slice(txid);
            v.extend(ip.octets().iter().zip(mask.iter()).map(|(a, m)| a ^ m));
        }
    }
    v
}

pub fn parse_xor_address(v: &[u8], txid: &[u8; 12]) -> Option<SocketAddr> {
    if v.len() < 8 { return None; }
    let port = u16::from_be_bytes([v[2], v[3]]) ^ (MAGIC_COOKIE >> 16) as u16;
    match v[1] {
        1 => {
            let x = u32::from_be_bytes([v[4], v[5], v[6], v[7]]) ^ MAGIC_COOKIE;
            Some(SocketAddr::new(IpAddr::V4(Ipv4Addr::from(x)), port))
        }
        2 if v.len() >= 20 => {
            let mut mask = [0u8; 16];
            mask[..4].copy_from_slice(&MAGIC_COOKIE.to_be_bytes());
            mask[4..].copy_from_slice(txid);
            let mut o = [0u8; 16];
            for i in 0..16 { o[i] = v[4 + i] ^ mask[i]; }
            Some(SocketAddr::new(IpAddr::V6(Ipv6Addr::from(o)), port))
        }
        _ => None,
    }
}

fn parse_plain_address(v: &[u8]) -> Option<SocketAddr> {
    if v.len() < 8 { return None; }
    let port = u16::from_be_bytes([v[2], v[3]]);
    match v[1] {
        1 => Some(SocketAddr::new(IpAddr::V4(Ipv4Addr::new(v[4], v[5], v[6], v[7])), port)),
        2 if v.len() >= 20 => {
            let mut o = [0u8; 16];
            o.copy_from_slice(&v[4..20]);
            Some(SocketAddr::new(IpAddr::V6(Ipv6Addr::from(o)), port))
        }
        _ => None,
    }
}

/// TURN ChannelData: channel number, length, data. Over UDP no padding is needed.
pub fn channel_data(number: u16, data: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(4 + data.len());
    out.extend_from_slice(&number.to_be_bytes());
    out.extend_from_slice(&(data.len() as u16).to_be_bytes());
    out.extend_from_slice(data);
    out
}

/// Parses ChannelData into (channel number, data). The length must fit in the datagram.
pub fn parse_channel_data(b: &[u8]) -> Option<(u16, &[u8])> {
    if !is_channel_data(b) { return None; }
    let number = u16::from_be_bytes([b[0], b[1]]);
    let len = u16::from_be_bytes([b[2], b[3]]) as usize;
    if b.len() < 4 + len { return None; }
    Some((number, &b[4..4 + len]))
}

/// CRC-32 (IEEE 802.3, the one FINGERPRINT uses).
pub fn crc32(data: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for &b in data {
        crc ^= b as u32;
        for _ in 0..8 {
            crc = if crc & 1 != 0 { (crc >> 1) ^ 0xEDB8_8320 } else { crc >> 1 };
        }
    }
    !crc
}

/// MD5 (RFC 1321), only for the TURN long-term credential key. Not used for anything else.
pub fn md5(input: &[u8]) -> [u8; 16] {
    const S: [u32; 64] = [
        7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22,
        5, 9, 14, 20, 5, 9, 14, 20, 5, 9, 14, 20, 5, 9, 14, 20,
        4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23,
        6, 10, 15, 21, 6, 10, 15, 21, 6, 10, 15, 21, 6, 10, 15, 21,
    ];
    let k: Vec<u32> = (0..64).map(|i| ((i as f64 + 1.0).sin().abs() * 4294967296.0) as u32).collect();
    let (mut a0, mut b0, mut c0, mut d0) = (0x67452301u32, 0xefcdab89u32, 0x98badcfeu32, 0x10325476u32);
    let mut msg = input.to_vec();
    let bit_len = (input.len() as u64).wrapping_mul(8);
    msg.push(0x80);
    while msg.len() % 64 != 56 { msg.push(0); }
    msg.extend_from_slice(&bit_len.to_le_bytes());
    for chunk in msg.chunks(64) {
        let m: Vec<u32> = (0..16).map(|i| u32::from_le_bytes([chunk[i * 4], chunk[i * 4 + 1], chunk[i * 4 + 2], chunk[i * 4 + 3]])).collect();
        let (mut a, mut b, mut c, mut d) = (a0, b0, c0, d0);
        for i in 0..64 {
            let (f, g) = match i / 16 {
                0 => ((b & c) | (!b & d), i),
                1 => ((d & b) | (!d & c), (5 * i + 1) % 16),
                2 => (b ^ c ^ d, (3 * i + 5) % 16),
                _ => (c ^ (b | !d), (7 * i) % 16),
            };
            let f = f.wrapping_add(a).wrapping_add(k[i]).wrapping_add(m[g]);
            a = d; d = c; c = b;
            b = b.wrapping_add(f.rotate_left(S[i]));
        }
        a0 = a0.wrapping_add(a); b0 = b0.wrapping_add(b); c0 = c0.wrapping_add(c); d0 = d0.wrapping_add(d);
    }
    let mut out = [0u8; 16];
    out[..4].copy_from_slice(&a0.to_le_bytes());
    out[4..8].copy_from_slice(&b0.to_le_bytes());
    out[8..12].copy_from_slice(&c0.to_le_bytes());
    out[12..].copy_from_slice(&d0.to_le_bytes());
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex(s: &str) -> Vec<u8> {
        let s: String = s.chars().filter(|c| c.is_ascii_hexdigit()).collect();
        (0..s.len() / 2).map(|i| u8::from_str_radix(&s[i * 2..i * 2 + 2], 16).unwrap()).collect()
    }
    fn to_hex(b: &[u8]) -> String { b.iter().map(|x| format!("{x:02x}")).collect() }

    fn hmac() -> impl Fn(&[u8], &[&[u8]]) -> [u8; 20] {
        let p = crate::peer::sha1_hmac_provider();
        move |k: &[u8], d: &[&[u8]]| p.sha1_hmac(k, d)
    }

    // RFC 5769 section 2.1: sample request (short-term credential).
    const REQ: &str = "000100582112a442b7e7a701bc34d686fa87dfae802200105354554e207465737420636c69656e74002400046e0001ff80290008932ff9b151263b36000600096576746a3a68367659202020000800149aeaa70cbfd8cb56781ef2b5b2d3f249c1b571a280280004e57a3bcf";
    // 2.2: sample IPv4 response.
    const RESP4: &str = "0101003c2112a442b7e7a701bc34d686fa87dfae8022000b7465737420766563746f7220002000080001a147e112a643000800142b91f599fd9e90c38c7489f92af9ba53f06be7d780280004c07d4c96";
    // 2.3: sample IPv6 response.
    const RESP6: &str = "010100482112a442b7e7a701bc34d686fa87dfae8022000b7465737420766563746f7220002000140002a1470113a9faa5d3f179bc25f4b5bed2b9d900080014a382954e4be67bf11784c97c8292c275bfe3ed4180280004c8fb0b4c";
    // 2.4: sample request with long-term authentication.
    const REQ_LT: &str = "000100602112a44278ad3433c6ad72c029da412e00060012e3839ee38388e383aae38383e382afe382b900000015001c662f2f3439396b39353464364f4c33346f4c394653547679363473410014000b6578616d706c652e6f72670000080014f67024656dd64a3e02b8e0712e85c9a28ca89666";
    const PASS: &[u8] = b"VOkJxbRl1RmTxUk/WvJxBt";

    #[test]
    fn rfc5769_request_integrity_and_fingerprint() {
        let b = hex(REQ);
        let m = Message::decode(&b).expect("decodes, fingerprint checks");
        assert_eq!((m.method, m.class), (BINDING, REQUEST));
        assert_eq!(m.string(ATTR_USERNAME).as_deref(), Some("evtj:h6vY"));
        assert_eq!(m.string(ATTR_SOFTWARE).as_deref(), Some("STUN test client"));
        let h = hmac();
        assert!(verify(&b, PASS, &h));
        assert!(!verify(&b, b"wrong", &h));
    }

    #[test]
    fn rfc5769_ipv4_response() {
        let b = hex(RESP4);
        let m = Message::decode(&b).unwrap();
        assert_eq!((m.method, m.class), (BINDING, SUCCESS));
        assert_eq!(m.mapped_address(), Some("192.0.2.1:32853".parse().unwrap()));
        assert!(verify(&b, PASS, &hmac()));
    }

    #[test]
    fn rfc5769_ipv6_response() {
        let b = hex(RESP6);
        let m = Message::decode(&b).unwrap();
        assert_eq!(m.mapped_address(), Some("[2001:db8:1234:5678:11:2233:4455:6677]:32853".parse().unwrap()));
        assert!(verify(&b, PASS, &hmac()));
    }

    #[test]
    fn rfc5769_long_term_request() {
        let b = hex(REQ_LT);
        let m = Message::decode(&b).unwrap();
        let user = m.string(ATTR_USERNAME).unwrap();
        assert_eq!(user, "\u{30DE}\u{30C8}\u{30EA}\u{30C3}\u{30AF}\u{30B9}");
        assert_eq!(m.string(ATTR_NONCE).as_deref(), Some("f//499k954d6OL34oL9FSTvy64sA"));
        assert_eq!(m.string(ATTR_REALM).as_deref(), Some("example.org"));
        let key = long_term_key(&user, "example.org", "TheMatrIX");
        assert!(verify(&b, &key, &hmac()));
    }

    #[test]
    fn rfc5769_request_reencodes_byte_for_byte() {
        // The vector pads USERNAME (its last plain attribute) with spaces where our encoder
        // writes zeros. Encode the same attributes, put the vector's pad bytes back, seal.
        let m = Message::decode(&hex(REQ)).unwrap();
        let mut plain = m.clone();
        plain.attrs.retain(|(t, _)| *t != ATTR_MESSAGE_INTEGRITY && *t != ATTR_FINGERPRINT);
        let mut prefix = plain.encode_attrs();
        let n = prefix.len();
        assert_eq!(&prefix[n - 3..], &[0, 0, 0]);
        prefix[n - 3..].copy_from_slice(b"   ");
        let h = hmac();
        assert_eq!(to_hex(&seal(prefix, Some(PASS), Some(&h), true)), REQ);
    }

    #[test]
    fn encode_decode_round_trip_with_integrity() {
        let h = hmac();
        let key = long_term_key("user", "realm", "pass");
        let mut m = Message::request(ALLOCATE);
        m.add(ATTR_REQUESTED_TRANSPORT, vec![17, 0, 0, 0]);
        m.add(ATTR_USERNAME, b"user".to_vec());
        m.add(ATTR_REALM, b"realm".to_vec());
        m.add(ATTR_NONCE, b"abc123".to_vec());
        m.add_xor_address(ATTR_XOR_PEER_ADDRESS, "203.0.113.9:40000".parse().unwrap());
        m.add_xor_address(ATTR_XOR_PEER_ADDRESS, "[2001:db8::7]:5000".parse().unwrap());
        let b = m.encode(Some(&key), Some(&h), true);
        assert_eq!(b.len() % 4, 0);
        let d = Message::decode(&b).unwrap();
        assert_eq!((d.method, d.class, d.txid), (ALLOCATE, REQUEST, m.txid));
        assert!(verify(&b, &key, &h));
        let peers: Vec<SocketAddr> = d.attrs.iter().filter(|(t, _)| *t == ATTR_XOR_PEER_ADDRESS).filter_map(|(_, v)| parse_xor_address(v, &d.txid)).collect();
        assert_eq!(peers, vec!["203.0.113.9:40000".parse().unwrap(), "[2001:db8::7]:5000".parse().unwrap()]);
        // a flipped bit fails the fingerprint
        let mut bad = b.clone();
        bad[30] ^= 1;
        assert!(Message::decode(&bad).is_none());
    }

    #[test]
    fn message_type_bits() {
        assert_eq!(message_type(BINDING, REQUEST), 0x0001);
        assert_eq!(message_type(BINDING, SUCCESS), 0x0101);
        assert_eq!(message_type(BINDING, ERROR), 0x0111);
        assert_eq!(message_type(ALLOCATE, REQUEST), 0x0003);
        assert_eq!(message_type(ALLOCATE, ERROR), 0x0113);
        assert_eq!(message_type(SEND, INDICATION), 0x0016);
        assert_eq!(message_type(DATA, INDICATION), 0x0017);
        assert_eq!(message_type(CHANNEL_BIND, SUCCESS), 0x0109);
        for t in [0x0001u16, 0x0101, 0x0111, 0x0003, 0x0113, 0x0016, 0x0017, 0x0109, 0x0008, 0x0118] {
            let (m, c) = split_type(t);
            assert_eq!(message_type(m, c), t);
        }
    }

    #[test]
    fn error_code_and_channel_data() {
        let mut m = Message::new(ALLOCATE, ERROR, [7; 12]);
        m.add(ATTR_ERROR_CODE, vec![0, 0, 4, 1, b'U', b'n', b'a']);
        let d = Message::decode(&m.encode(None, None, false)).unwrap();
        assert_eq!(d.error_code(), Some((401, "Una".into())));
        let cd = channel_data(0x4001, b"hello");
        assert!(is_channel_data(&cd) && !is_stun(&cd));
        assert_eq!(parse_channel_data(&cd), Some((0x4001, &b"hello"[..])));
        assert_eq!(parse_channel_data(&cd[..6]), None);
    }

    #[test]
    fn md5_and_crc32_known_answers() {
        assert_eq!(to_hex(&md5(b"")), "d41d8cd98f00b204e9800998ecf8427e");
        assert_eq!(to_hex(&md5(b"abc")), "900150983cd24fb0d6963f7d28e17f72");
        assert_eq!(to_hex(&md5(b"message digest")), "f96b697d7cb7938d525a2f31aaf161d0");
        assert_eq!(to_hex(&md5(b"12345678901234567890123456789012345678901234567890123456789012345678901234567890")), "57edf4a22be3c955ac49da2e2107b67a");
        assert_eq!(crc32(b"123456789"), 0xCBF4_3926);
    }
}
