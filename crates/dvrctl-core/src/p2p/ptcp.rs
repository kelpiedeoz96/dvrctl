//! PTCP ("phony TCP"): Dahua's TCP-over-UDP framing.
//!
//! Ported from dh-p2p (`src/ptcp.rs`), MIT, © khoanguyen-3fc. Every parse returns a
//! `Result` instead of panicking on a malformed datagram.
//!
//! Header (24 bytes, big endian): `"PTCP" sent recv pid lmid rmid`, then the body:
//! `type(1) len(3) realm(4) padding(4) data` for realm packets.
//!
//! PTCP is reliable like TCP, over UDP: `sent` is the byte offset of a packet in its sender's
//! stream and `recv` acknowledges every byte received so far. The relay loses and duplicates
//! datagrams, and the device retransmits what we don't acknowledge, so [`Session`] delivers
//! packets strictly in order (duplicates dropped, early ones held back), acknowledges the next
//! byte it expects, and keeps our own packets until the device acknowledges them, to
//! retransmit them (dh-p2p did neither: one lost or repeated packet desynchronised the
//! counters for good and the device stopped answering).

use std::collections::{HashMap, VecDeque};
use std::time::{Duration, Instant};

use super::P2pError;

pub const MAGIC: &[u8; 4] = b"PTCP";
pub const HEADER_LEN: usize = 24;

const SYNC: &[u8; 4] = b"\x00\x03\x01\x00";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Body {
    /// Empty body: an acknowledgement.
    Empty,
    Sync,
    /// TCP data of one realm (one tunnelled connection).
    Payload { realm: u32, data: Vec<u8> },
    /// Opens `realm` towards `port` on the device (always 127.0.0.1 there).
    Bind { realm: u32, port: u32 },
    /// `CONN` / `DISC` for a realm.
    Status { realm: u32, status: String },
    Heartbeat,
    /// Anything else (0x17/0x19/0x1a/0x1b handshake commands), raw.
    Command(Vec<u8>),
}

impl Body {
    pub fn parse(data: &[u8]) -> Result<Body, P2pError> {
        if data.is_empty() {
            return Ok(Body::Empty);
        }
        if data.len() < 4 {
            return Err(bad(format!("cuerpo de {} bytes", data.len())));
        }
        let realm_hdr = || -> Result<(u32, &[u8]), P2pError> {
            if data.len() < 12 {
                return Err(bad(format!("paquete 0x{:02x} de {} bytes", data[0], data.len())));
            }
            Ok((be32(&data[4..8]), &data[12..]))
        };
        Ok(match data[0] {
            0x00 => Body::Sync,
            0x10 => {
                let (realm, payload) = realm_hdr()?;
                let len = (be32(&data[0..4]) & 0xFFFF) as usize;
                if len != payload.len() {
                    return Err(bad(format!("longitud {len} ≠ {} bytes de datos", payload.len())));
                }
                Body::Payload { realm, data: payload.to_vec() }
            }
            0x11 => {
                let (realm, rest) = realm_hdr()?;
                if rest.len() < 4 {
                    return Err(bad("Bind sin puerto".into()));
                }
                Body::Bind { realm, port: be32(&rest[0..4]) }
            }
            0x12 => {
                let (realm, rest) = realm_hdr()?;
                Body::Status { realm, status: String::from_utf8_lossy(rest).into_owned() }
            }
            0x13 => Body::Heartbeat,
            _ => Body::Command(data.to_vec()),
        })
    }

    pub fn serialize(&self) -> Vec<u8> {
        let realm_pkt = |kind: u32, realm: u32, rest: &[u8]| {
            let mut v = Vec::with_capacity(12 + rest.len());
            v.extend_from_slice(&kind.to_be_bytes());
            v.extend_from_slice(&realm.to_be_bytes());
            v.extend_from_slice(&[0; 4]);
            v.extend_from_slice(rest);
            v
        };
        match self {
            Body::Empty => Vec::new(),
            Body::Sync => SYNC.to_vec(),
            Body::Payload { realm, data } => realm_pkt(0x1000_0000 | data.len() as u32, *realm, data),
            Body::Bind { realm, port } => {
                let mut rest = port.to_be_bytes().to_vec();
                rest.extend_from_slice(&[127, 0, 0, 1]);
                realm_pkt(0x1100_0000, *realm, &rest)
            }
            Body::Status { realm, status } => realm_pkt(0x1200_0000, *realm, status.as_bytes()),
            Body::Heartbeat => realm_pkt(0x1300_0000, 0, &[]),
            Body::Command(data) => data.clone(),
        }
    }

    /// Bytes this body adds to the `sent`/`recv` counters.
    pub fn len(&self) -> usize {
        match self {
            Body::Empty => 0,
            Body::Sync => 4,
            Body::Payload { data, .. } => 12 + data.len(),
            Body::Bind { .. } => 20,
            Body::Status { status, .. } => 12 + status.len(),
            Body::Heartbeat => 12,
            Body::Command(data) => data.len(),
        }
    }

    pub fn is_empty(&self) -> bool {
        matches!(self, Body::Empty)
    }

    /// Short description for debug logs (never the payload bytes).
    pub fn summary(&self) -> String {
        match self {
            Body::Empty => "ack".into(),
            Body::Sync => "sync".into(),
            Body::Payload { realm, data } => format!("datos realm {realm:08x} ({} B)", data.len()),
            Body::Bind { realm, port } => format!("bind realm {realm:08x} → :{port}"),
            Body::Status { realm, status } => format!("estado realm {realm:08x} {status}"),
            Body::Heartbeat => "heartbeat".into(),
            Body::Command(d) => format!("comando 0x{:02x} ({} B)", d.first().copied().unwrap_or(0), d.len()),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Packet {
    pub sent: u32,
    pub recv: u32,
    pub pid: u32,
    pub lmid: u32,
    pub rmid: u32,
    pub body: Body,
}

impl Packet {
    pub fn parse(data: &[u8]) -> Result<Packet, P2pError> {
        if data.len() < HEADER_LEN || &data[0..4] != MAGIC {
            return Err(bad(format!("no es un paquete PTCP ({} bytes)", data.len())));
        }
        Ok(Packet {
            sent: be32(&data[4..8]),
            recv: be32(&data[8..12]),
            pid: be32(&data[12..16]),
            lmid: be32(&data[16..20]),
            rmid: be32(&data[20..24]),
            body: Body::parse(&data[HEADER_LEN..])?,
        })
    }

    pub fn serialize(&self) -> Vec<u8> {
        let body = self.body.serialize();
        let mut v = Vec::with_capacity(HEADER_LEN + body.len());
        v.extend_from_slice(MAGIC);
        for n in [self.sent, self.recv, self.pid, self.lmid, self.rmid] {
            v.extend_from_slice(&n.to_be_bytes());
        }
        v.extend_from_slice(&body);
        v
    }
}

/// Packets received ahead of a gap that are kept until the gap is filled.
const MAX_AHEAD: usize = 1024;

/// One of our packets that the peer has not acknowledged yet.
#[derive(Debug, Clone)]
struct Unacked {
    /// Stream offset right after this packet.
    end: u32,
    bytes: Vec<u8>,
    last: Instant,
    tries: u32,
    /// The peer asked for it again (repeated ack): send it at the next chance.
    force: bool,
}

/// `a` comes before `b` in a wrapping u32 stream.
fn before(a: u32, b: u32) -> bool {
    (a.wrapping_sub(b) as i32) < 0
}

/// One PTCP session (one per UDP peer): counters, in-order delivery and retransmission.
#[derive(Debug, Default, Clone)]
pub struct Session {
    sent: u32,
    recv: u32,
    count: u32,
    id: u32,
    rmid: u32,
    /// Packets that arrived ahead of a missing one (loss or reordering on the path).
    pub out_of_order: u64,
    /// Packets received again (the peer retransmitted them; dropped).
    pub duplicates: u64,
    /// Our packets sent again because the peer did not acknowledge them in time.
    pub retransmits: u64,
    ahead: HashMap<u32, Packet>,
    ready: VecDeque<Packet>,
    unacked: VecDeque<Unacked>,
    /// Last acknowledgement seen and how many times in a row (duplicate acks = the peer is
    /// missing the packet that starts there).
    last_ack: u32,
    same_ack: u32,
}

impl Session {
    pub fn new() -> Self {
        Self::default()
    }

    /// Stamps `body` with the session counters and advances them.
    pub fn send(&mut self, body: Body) -> Packet {
        let pid = match body {
            Body::Sync => 0x0002_FFFF,
            _ => 0x0000_FFFFu32.wrapping_sub(self.count),
        };
        let p = Packet { sent: self.sent, recv: self.recv, pid, lmid: self.id, rmid: self.rmid, body };
        self.sent = self.sent.wrapping_add(p.body.len() as u32);
        self.id = self.id.wrapping_add(1);
        if !matches!(p.body, Body::Sync | Body::Empty) {
            self.count = self.count.wrapping_add(1);
        }
        p
    }

    /// Keeps a packet we just sent (`bytes` = as sent) until the peer acknowledges it.
    /// Acks (empty bodies) are not tracked.
    pub fn track(&mut self, p: &Packet, bytes: Vec<u8>, now: Instant) {
        if p.body.is_empty() {
            return;
        }
        let end = p.sent.wrapping_add(p.body.len() as u32);
        self.unacked.push_back(Unacked { end, bytes, last: now, tries: 0, force: false });
    }

    /// Forgets unacknowledged packets (the handshake's commands are never resent).
    pub fn forget_unacked(&mut self) {
        self.unacked.clear();
    }

    /// Our packets still waiting for an acknowledgement.
    pub fn unacked(&self) -> usize {
        self.unacked.len()
    }

    /// Packets to send again now: unacknowledged for `rto` (doubling on every try, up to 8×),
    /// or asked for again by the peer (fast retransmit, not counted as a try).
    pub fn due(&mut self, now: Instant, rto: Duration) -> Vec<Vec<u8>> {
        let mut out = Vec::new();
        for u in &mut self.unacked {
            let wait = rto * (1u32 << u.tries.min(3));
            let since = now.duration_since(u.last);
            if u.force && since >= rto / 4 {
                u.force = false;
                u.last = now;
                out.push(u.bytes.clone());
            } else if since >= wait {
                u.last = now;
                u.tries += 1;
                out.push(u.bytes.clone());
            }
        }
        self.retransmits += out.len() as u64;
        out
    }

    /// Most retransmissions of a single packet still unacknowledged.
    pub fn max_tries(&self) -> u32 {
        self.unacked.iter().map(|u| u.tries).max().unwrap_or(0)
    }

    /// Accounts for a received packet: takes its acknowledgement, and queues it (and any
    /// packets it unblocks) for [`Session::pop`] if it is the next in order. Acks are always
    /// queued; duplicates are dropped; early packets wait for the missing ones.
    pub fn push(&mut self, p: Packet) {
        self.rmid = p.lmid;
        while let Some(front) = self.unacked.front() {
            if before(p.recv, front.end) {
                break;
            }
            self.unacked.pop_front();
        }
        if p.recv == self.last_ack {
            self.same_ack += 1;
            // Third time the same ack: the packet starting there was lost.
            if self.same_ack >= 2
                && let Some(front) = self.unacked.front_mut()
            {
                front.force = true;
            }
        } else if !before(p.recv, self.last_ack) {
            (self.last_ack, self.same_ack) = (p.recv, 0);
        }
        if p.body.is_empty() {
            self.ready.push_back(p);
        } else if p.sent == self.recv {
            self.deliver(p);
            while let Some(next) = self.ahead.remove(&self.recv) {
                self.deliver(next);
            }
        } else if before(p.sent, self.recv) {
            self.duplicates += 1;
        } else {
            self.out_of_order += 1;
            if self.ahead.len() < MAX_AHEAD {
                self.ahead.entry(p.sent).or_insert(p);
            }
        }
    }

    fn deliver(&mut self, p: Packet) {
        self.recv = self.recv.wrapping_add(p.body.len() as u32);
        self.ready.push_back(p);
    }

    /// Next packet in order, if any.
    pub fn pop(&mut self) -> Option<Packet> {
        self.ready.pop_front()
    }

    /// Byte offset we expect next from the peer (what our acks say).
    pub fn expected(&self) -> u32 {
        self.recv
    }
}

fn be32(b: &[u8]) -> u32 {
    u32::from_be_bytes([b[0], b[1], b[2], b[3]])
}

fn bad(what: String) -> P2pError {
    P2pError::Protocol(format!("paquete PTCP inválido: {what}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn known_bytes() {
        // Bind of realm 0x01020304 to port 554, as dh-p2p sends it.
        let b = Body::Bind { realm: 0x0102_0304, port: 554 };
        assert_eq!(
            b.serialize(),
            b"\x11\x00\x00\x00\x01\x02\x03\x04\x00\x00\x00\x00\x00\x00\x02\x2a\x7f\x00\x00\x01"
        );
        assert_eq!(b.len(), b.serialize().len());
        assert_eq!(Body::Heartbeat.serialize(), b"\x13\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00");
        let p = Body::Payload { realm: 7, data: b"OPTIONS".to_vec() };
        assert_eq!(&p.serialize()[..4], b"\x10\x00\x00\x07");
        let st = Body::Status { realm: 7, status: "DISC".into() };
        assert_eq!(st.serialize(), b"\x12\x00\x00\x00\x00\x00\x00\x07\x00\x00\x00\x00DISC");
    }

    #[test]
    fn roundtrip_all_bodies() {
        for body in [
            Body::Empty,
            Body::Sync,
            Body::Payload { realm: 0xdead_beef, data: vec![1, 2, 3] },
            Body::Bind { realm: 9, port: 80 },
            Body::Status { realm: 9, status: "CONN".into() },
            Body::Heartbeat,
            Body::Command(b"\x1a\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00sig".to_vec()),
        ] {
            let pkt = Packet { sent: 1, recv: 2, pid: 3, lmid: 4, rmid: 5, body: body.clone() };
            let bytes = pkt.serialize();
            assert_eq!(bytes.len(), HEADER_LEN + body.len(), "{body:?}");
            assert_eq!(Packet::parse(&bytes).unwrap(), pkt);
        }
    }

    #[test]
    fn malformed_is_error_not_panic() {
        assert!(Packet::parse(b"").is_err());
        assert!(Packet::parse(b"HTTP/1.1 200 OK\r\n\r\n\0\0\0\0\0\0").is_err());
        let mut short = Packet { sent: 0, recv: 0, pid: 0, lmid: 0, rmid: 0, body: Body::Empty }.serialize();
        short.extend_from_slice(b"\x10\x00");
        assert!(Packet::parse(&short).is_err());
        // Payload whose length field lies.
        assert!(Body::parse(b"\x10\x00\x00\x09\x00\x00\x00\x01\x00\x00\x00\x00abc").is_err());
        assert!(Body::parse(b"\x11\x00\x00\x00\x00\x00\x00\x01\x00\x00\x00\x00").is_err());
        assert!(Body::parse(b"\x12\x00\x00").is_err());
    }

    #[test]
    fn session_counters_like_dh_p2p() {
        let mut s = Session::new();
        let a = s.send(Body::Sync);
        assert_eq!((a.sent, a.pid, a.lmid), (0, 0x0002_FFFF, 0));
        let b = s.send(Body::Heartbeat);
        assert_eq!((b.sent, b.pid, b.lmid), (4, 0x0000_FFFF, 1));
        let c = s.send(Body::Empty);
        assert_eq!((c.sent, c.pid, c.lmid), (16, 0x0000_FFFE, 2));
        let d = s.send(Body::Heartbeat);
        assert_eq!(d.pid, 0x0000_FFFE, "acks do not advance pid");

        let incoming = Packet { sent: 0, recv: 0, pid: 0, lmid: 77, rmid: 0, body: Body::Sync };
        s.push(incoming);
        assert_eq!(s.pop().map(|p| p.body), Some(Body::Sync));
        let e = s.send(Body::Empty);
        assert_eq!((e.recv, e.rmid), (4, 77));
        assert_eq!(s.out_of_order, 0);
    }

    fn from_peer(sent: u32, recv: u32, body: Body) -> Packet {
        Packet { sent, recv, pid: 0, lmid: sent, rmid: 0, body }
    }

    fn data(n: u8) -> Body {
        // 12 + 4 = 16 bytes in the stream.
        Body::Payload { realm: 1, data: vec![n; 4] }
    }

    #[test]
    fn delivers_in_order_drops_duplicates_and_waits_for_gaps() {
        let mut s = Session::new();
        s.push(from_peer(0, 0, data(1)));
        // The peer retransmits the first one (it missed our ack): dropped, not counted.
        s.push(from_peer(0, 0, data(1)));
        assert_eq!(s.duplicates, 1);
        assert_eq!(s.expected(), 16);
        // 32 arrives before 16 (lost or reordered): held back.
        s.push(from_peer(32, 0, data(3)));
        assert_eq!((s.out_of_order, s.expected()), (1, 16));
        let got: Vec<Body> = std::iter::from_fn(|| s.pop()).map(|p| p.body).collect();
        assert_eq!(got, vec![data(1)]);
        // The missing one arrives: both come out, in order.
        s.push(from_peer(16, 0, data(2)));
        let got: Vec<Body> = std::iter::from_fn(|| s.pop()).map(|p| p.body).collect();
        assert_eq!(got, vec![data(2), data(3)]);
        assert_eq!(s.expected(), 48);
        // Our acks always say the next byte we expect.
        assert_eq!(s.send(Body::Empty).recv, 48);
    }

    #[test]
    fn keeps_our_packets_until_acknowledged_and_resends_them() {
        let mut s = Session::new();
        let t0 = Instant::now();
        let rto = Duration::from_millis(100);
        for n in 1..=3 {
            let p = s.send(data(n));
            s.track(&p, p.serialize(), t0);
        }
        let ack = s.send(Body::Empty);
        s.track(&ack, ack.serialize(), t0); // acks are never tracked
        assert_eq!(s.unacked(), 3);
        assert!(s.due(t0 + Duration::from_millis(50), rto).is_empty());
        // The peer acknowledged the first packet only.
        s.push(from_peer(0, 16, Body::Empty));
        assert_eq!(s.unacked(), 2);
        let again = s.due(t0 + rto, rto);
        assert_eq!(again.len(), 2);
        assert_eq!(Packet::parse(&again[0]).unwrap().body, data(2));
        assert_eq!((s.retransmits, s.max_tries()), (2, 1));
        // Backoff: the next retry waits twice as long.
        assert!(s.due(t0 + rto + rto, rto).is_empty());
        assert_eq!(s.due(t0 + rto * 3, rto).len(), 2);
        // The peer keeps asking for byte 16 (duplicate acks): packet 2 goes out right away,
        // without waiting for the timeout and without counting as a try.
        for _ in 0..3 {
            s.push(from_peer(0, 16, Body::Empty));
        }
        let now = t0 + rto * 3 + rto / 2;
        let fast = s.due(now, rto);
        assert_eq!(fast.len(), 1);
        assert_eq!(Packet::parse(&fast[0]).unwrap().body, data(2));
        assert_eq!(s.max_tries(), 2);
        // An ack for everything empties the queue.
        s.push(from_peer(0, 48, Body::Empty));
        assert_eq!(s.unacked(), 0);
    }

    #[test]
    fn counters_wrap_around() {
        assert!(before(u32::MAX - 5, 3));
        assert!(!before(3, u32::MAX - 5));
        assert!(!before(7, 7));
    }
}
