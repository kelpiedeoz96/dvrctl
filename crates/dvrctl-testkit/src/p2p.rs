//! Fake Dahua P2P cloud on 127.0.0.1: main server, p2p server, relay and relay agent.
//! The agent also plays the device at the PTCP level: it accepts Binds to ports 80 and
//! 554 and either echoes every payload back prefixed with `"<port>:"`, or (with
//! `forward`) connects each realm to a local TCP server such as `FakeDahua`. Tests never
//! reach easy4ipcloud.com or a real device.
//!
//! The PubAddr given for the direct route is a silent socket, so hole punching always
//! times out (as it does on the real LAN without NAT loopback).

use std::collections::HashMap;
use std::net::{SocketAddr, UdpSocket};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

pub const SERIAL: &str = "FAKESN0001";
const TOKEN: &str = "tok-fake-123";

#[derive(Clone)]
pub struct P2pBehavior {
    /// `/online/p2psrv/<SN>` knows the device.
    pub online: bool,
    /// Code for the p2p-channel answer (200, or 403 to ask for P2P auth).
    pub channel_code: u16,
    /// After answering the relay Sync, the agent goes silent (device "dies").
    pub silent_after_sync: bool,
    /// Instead of echoing, connect each `(device port, local port)`: a Bind to the device
    /// port is connected to `127.0.0.1:<local port>`. Other ports are refused.
    pub forward: Vec<(u32, u16)>,
    /// Lossy relay, once data flows (after the first Bind): drop every Nth datagram in each
    /// direction (0 = never). The agent is a reliable PTCP peer like the device: it
    /// retransmits what is not acknowledged and ignores what arrives out of order.
    pub loss_every: u32,
    /// Send every Nth packet twice (0 = never), like a relay that duplicates.
    pub dup_every: u32,
}

impl Default for P2pBehavior {
    fn default() -> Self {
        P2pBehavior {
            online: true,
            channel_code: 200,
            silent_after_sync: false,
            forward: Vec::new(),
            loss_every: 0,
            dup_every: 0,
        }
    }
}

#[derive(Default)]
struct State {
    /// DH request lines (`DHGET /path`), in arrival order, on every socket.
    requests: Vec<String>,
    /// Every DH request carried a WSSE header.
    all_wsse: bool,
    /// Client address that called /relay/start.
    client: Option<SocketAddr>,
    /// Realms opened (Bind) and their remote port.
    binds: HashMap<u32, u32>,
    /// Forwarding connections of the realms (with `forward`).
    conns: HashMap<u32, std::net::TcpStream>,
    /// Realms the client closed with DISC.
    discs: Vec<u32>,
    heartbeats: u32,
    /// Acks from the client for bytes the agent never sent (counter bug).
    bad_acks: u32,
    /// Datagrams dropped / duplicated / resent by the agent.
    dropped: u32,
    duplicated: u32,
    resent: u32,
}

pub struct FakeP2p {
    /// Address to use as `TunnelOpts::server`.
    pub server: String,
    state: Arc<Mutex<State>>,
}

impl FakeP2p {
    pub fn start(behavior: P2pBehavior) -> Self {
        let bind = || UdpSocket::bind("127.0.0.1:0").expect("bind 127.0.0.1");
        let (main, p2psrv, relay, agent, punch) = (bind(), bind(), bind(), bind(), bind());
        let addr = |s: &UdpSocket| s.local_addr().unwrap();
        let (p2psrv_a, relay_a, agent_a, punch_a) = (addr(&p2psrv), addr(&relay), addr(&agent), addr(&punch));
        let server = addr(&main).to_string();
        let state = Arc::new(Mutex::new(State { all_wsse: true, ..Default::default() }));

        // Main server. relay-channel makes the *agent* answer the client.
        let st = state.clone();
        let agent_tx = agent.try_clone().unwrap();
        let b = behavior.clone();
        std::thread::spawn(move || {
            serve_dh(&main, &st, |path, from| {
                if path == "/probe/p2psrv" {
                    vec![ok("")]
                } else if path == format!("/online/p2psrv/{SERIAL}") && b.online {
                    vec![ok(&format!("<body><US>{p2psrv_a}</US></body>"))]
                } else if path.starts_with("/online/p2psrv/") {
                    vec!["HTTP/1.1 404 Not Found\r\nCSeq: 1\r\n\r\n".into()]
                } else if path == "/online/relay" {
                    vec![ok(&format!("<body><Address>{relay_a}</Address></body>"))]
                } else if path == format!("/device/{SERIAL}/p2p-channel") {
                    let last = if b.channel_code == 200 {
                        ok(&format!("<body><PubAddr>{punch_a}</PubAddr><LocalAddr>127.0.0.1:9</LocalAddr></body>"))
                    } else {
                        format!("HTTP/1.1 {} Forbidden\r\nCSeq: 1\r\n\r\n", b.channel_code)
                    };
                    vec!["HTTP/1.1 100 Trying\r\nCSeq: 1\r\n\r\n".into(), last]
                } else if path == format!("/device/{SERIAL}/relay-channel") {
                    let _ = agent_tx.send_to(ok("Server Nat Info!").as_bytes(), from);
                    vec![]
                } else {
                    vec!["HTTP/1.1 400 Bad Request\r\n\r\n".into()]
                }
            })
        });

        let st = state.clone();
        std::thread::spawn(move || {
            serve_dh(&p2psrv, &st, |path, _| {
                if path == format!("/probe/device/{SERIAL}") { vec![ok("")] } else { vec![] }
            })
        });

        let st = state.clone();
        std::thread::spawn(move || {
            serve_dh(&relay, &st, |path, _| {
                if path == "/relay/agent" {
                    vec![ok(&format!("<body><Token>{TOKEN}</Token><Agent>{agent_a}</Agent></body>"))]
                } else {
                    vec![]
                }
            })
        });

        let st = state.clone();
        std::thread::spawn(move || run_agent(agent, st, behavior));

        // The "device's public address": swallows the punch and never answers.
        std::thread::spawn(move || {
            let mut buf = [0u8; 2048];
            while punch.recv_from(&mut buf).is_ok() {}
        });

        FakeP2p { server, state }
    }

    pub fn requests(&self) -> Vec<String> {
        self.state.lock().unwrap().requests.clone()
    }

    pub fn all_requests_had_wsse(&self) -> bool {
        self.state.lock().unwrap().all_wsse
    }

    /// Remote ports of the realms opened so far.
    pub fn bound_ports(&self) -> Vec<u32> {
        let mut v: Vec<u32> = self.state.lock().unwrap().binds.values().copied().collect();
        v.sort();
        v
    }

    pub fn discs(&self) -> usize {
        self.state.lock().unwrap().discs.len()
    }

    pub fn heartbeats(&self) -> u32 {
        self.state.lock().unwrap().heartbeats
    }

    /// Acks that claimed bytes the agent never sent (must stay 0).
    pub fn bad_acks(&self) -> u32 {
        self.state.lock().unwrap().bad_acks
    }

    /// (dropped, duplicated, resent by the agent) datagrams.
    pub fn link_stats(&self) -> (u32, u32, u32) {
        let s = self.state.lock().unwrap();
        (s.dropped, s.duplicated, s.resent)
    }
}

fn ok(body: &str) -> String {
    format!("HTTP/1.1 200 OK\r\nCSeq: 1\r\n\r\n{body}")
}

/// Parses `DHGET /path HTTP/1.1` requests and sends whatever `answer` returns.
fn serve_dh(sock: &UdpSocket, st: &Mutex<State>, mut answer: impl FnMut(&str, SocketAddr) -> Vec<String>) {
    let mut buf = [0u8; 65_536];
    while let Ok((n, from)) = sock.recv_from(&mut buf) {
        let Some((method, path, wsse)) = parse_dh(&buf[..n]) else { continue };
        {
            let mut s = st.lock().unwrap();
            s.requests.push(format!("{method} {path}"));
            s.all_wsse &= wsse;
        }
        for reply in answer(&path, from) {
            let _ = sock.send_to(reply.as_bytes(), from);
            std::thread::sleep(Duration::from_millis(5));
        }
    }
}

fn parse_dh(data: &[u8]) -> Option<(String, String, bool)> {
    let text = String::from_utf8_lossy(data);
    let mut first = text.lines().next()?.split(' ');
    let method = first.next()?.to_string();
    if method != "DHGET" && method != "DHPOST" {
        return None;
    }
    let path = first.next()?.to_string();
    let wsse = text.contains("Authorization: WSSE profile=\"UsernameToken\"")
        && text.contains("X-WSSE: UsernameToken Username=\"")
        && text.contains("PasswordDigest=\"");
    Some((method, path, wsse))
}

/// The agent's side of the PTCP session (shared with the forwarding and resend threads).
struct Out {
    sock: UdpSocket,
    to: Option<SocketAddr>,
    sent: u32,
    recv: u32,
    id: u32,
    rmid: u32,
    /// Lossy link once data flows.
    lossy: bool,
    loss_every: u32,
    dup_every: u32,
    n_out: u32,
    /// (end offset, datagram, last sent) not yet acknowledged by the client.
    unacked: Vec<(u32, Vec<u8>, Instant)>,
    st: Arc<Mutex<State>>,
}

impl Out {
    fn send(&mut self, body: &[u8]) {
        let Some(to) = self.to else { return };
        let mut p = b"PTCP".to_vec();
        for v in [self.sent, self.recv, 0x0000_FFFF, self.id, self.rmid] {
            p.extend_from_slice(&v.to_be_bytes());
        }
        p.extend_from_slice(body);
        self.sent = self.sent.wrapping_add(body.len() as u32);
        self.id += 1;
        if !body.is_empty() && self.lossy {
            self.unacked.push((self.sent, p.clone(), Instant::now()));
        }
        self.transmit(&p, to);
    }

    /// One datagram over the (maybe lossy) link.
    fn transmit(&mut self, p: &[u8], to: SocketAddr) {
        self.n_out += 1;
        if self.lossy && self.loss_every > 0 && self.n_out.is_multiple_of(self.loss_every) {
            self.st.lock().unwrap().dropped += 1;
            return;
        }
        let _ = self.sock.send_to(p, to);
        if self.lossy && self.dup_every > 0 && self.n_out.is_multiple_of(self.dup_every) {
            self.st.lock().unwrap().duplicated += 1;
            let _ = self.sock.send_to(p, to);
        }
    }

    /// The client acknowledged everything before `recv`.
    fn acked(&mut self, recv: u32) {
        if (self.sent.wrapping_sub(recv) as i32) < 0 {
            self.st.lock().unwrap().bad_acks += 1;
        }
        self.unacked.retain(|(end, _, _)| (recv.wrapping_sub(*end) as i32) < 0);
    }

    fn resend_due(&mut self) {
        let Some(to) = self.to else { return };
        let now = Instant::now();
        let due: Vec<Vec<u8>> = self
            .unacked
            .iter_mut()
            .filter(|(_, _, last)| now.duration_since(*last) >= Duration::from_millis(150))
            .map(|(_, p, last)| {
                *last = now;
                p.clone()
            })
            .collect();
        for p in due {
            self.st.lock().unwrap().resent += 1;
            self.transmit(&p, to);
        }
    }
}

fn realm_pkt(kind: u8, realm: u32, rest: &[u8]) -> Vec<u8> {
    let mut v = vec![kind, 0, 0, 0];
    if kind == 0x10 {
        v[2..4].copy_from_slice(&(rest.len() as u16).to_be_bytes());
    }
    v.extend_from_slice(&realm.to_be_bytes());
    v.extend_from_slice(&[0; 4]);
    v.extend_from_slice(rest);
    v
}

/// Relay agent + device: DH `/relay/start`, then PTCP.
fn run_agent(sock: UdpSocket, st: Arc<Mutex<State>>, behavior: P2pBehavior) {
    let out = Arc::new(Mutex::new(Out {
        sock: sock.try_clone().unwrap(),
        to: None,
        sent: 0,
        recv: 0,
        id: 0,
        rmid: 0,
        lossy: false,
        loss_every: behavior.loss_every,
        dup_every: behavior.dup_every,
        n_out: 0,
        unacked: Vec::new(),
        st: st.clone(),
    }));
    let resender = out.clone();
    std::thread::spawn(move || {
        loop {
            std::thread::sleep(Duration::from_millis(50));
            resender.lock().unwrap().resend_due();
        }
    });
    let mut n_in: u32 = 0;
    let mut buf = [0u8; 65_536];
    let mut silent = false;
    // Like the real device: once a signature was requested (0x17), no data flows until
    // the client signs in (0x19 → 0x1a, 0x1b).
    let mut awaiting_sign_in = false;
    while let Ok((n, from)) = sock.recv_from(&mut buf) {
        let data = &buf[..n];
        if let Some((method, path, wsse)) = parse_dh(data) {
            {
                let mut s = st.lock().unwrap();
                s.requests.push(format!("{method} {path}"));
                s.all_wsse &= wsse;
                if path == format!("/relay/start/{TOKEN}") {
                    s.client = Some(from);
                }
            }
            let _ = sock.send_to(ok("").as_bytes(), from);
            continue;
        }
        if n < 24 || &data[..4] != b"PTCP" || silent {
            continue;
        }
        let body = &data[24..];
        let hdr = |i: usize| u32::from_be_bytes([data[i], data[i + 1], data[i + 2], data[i + 3]]);
        let (their_sent, their_recv) = (hdr(4), hdr(8));
        let mut o = out.lock().unwrap();
        o.to = Some(from);
        if o.lossy {
            n_in += 1;
            if o.loss_every > 0 && n_in.is_multiple_of(o.loss_every) {
                st.lock().unwrap().dropped += 1;
                continue; // lost on the way in
            }
        }
        o.acked(their_recv);
        o.rmid = hdr(16);
        if body.is_empty() {
            continue;
        }
        if their_sent != o.recv {
            if std::env::var_os("FAKE_DEBUG").is_some() {
                eprintln!("[fake] fuera de orden: sent={their_sent} esperaba {} tipo {:02x}", o.recv, body[0]);
            }
            // Repeated or early: ignore it and say again what we expect (like the device).
            o.send(&[]);
            continue;
        }
        o.recv = o.recv.wrapping_add(body.len() as u32);
        let be = |i: usize| u32::from_be_bytes([body[i], body[i + 1], body[i + 2], body[i + 3]]);
        match body[0] {
            0x00 => {
                o.send(b"\x00\x03\x01\x00");
                silent = behavior.silent_after_sync;
            }
            0x17 => {
                awaiting_sign_in = true;
                o.send(b"\x18\0\0\0\0\0\0\0\0\0\0\0SIGN");
            }
            0x19 => {
                let good = body.get(12..) == Some(&b"SIGN"[..]);
                o.send(if good { b"\x1a\0\0\0\0\0\0\0\0\0\0\0OKAY" } else { b"\x0a\0\0\0" });
            }
            0x1b => {
                awaiting_sign_in = false;
                o.send(&[]);
            }
            0x13 => {
                st.lock().unwrap().heartbeats += 1;
                o.send(&[]);
            }
            0x11 if body.len() >= 20 => {
                let (realm, port) = (be(4), be(12));
                o.send(&[]);
                o.lossy = true;
                let target = if behavior.forward.is_empty() {
                    (port == 80 || port == 554).then_some(None)
                } else {
                    behavior.forward.iter().find(|(p, _)| *p == port).map(|(_, local)| Some(*local))
                };
                let conn = match target {
                    Some(Some(local)) => std::net::TcpStream::connect(("127.0.0.1", local)).ok().map(Some),
                    Some(None) => Some(None),
                    None => None,
                };
                match conn {
                    Some(c) => {
                        let mut s = st.lock().unwrap();
                        s.binds.insert(realm, port);
                        if let Some(c) = c {
                            let reader = c.try_clone().unwrap();
                            s.conns.insert(realm, c);
                            let out2 = out.clone();
                            std::thread::spawn(move || pump_back(reader, realm, out2));
                        }
                        drop(s);
                        o.send(&realm_pkt(0x12, realm, b"CONN"));
                    }
                    None => o.send(&realm_pkt(0x12, realm, b"DISC")),
                }
            }
            0x10 if body.len() >= 12 => {
                let realm = be(4);
                o.send(&[]);
                if awaiting_sign_in {
                    continue;
                }
                let mut s = st.lock().unwrap();
                if let Some(c) = s.conns.get_mut(&realm) {
                    use std::io::Write;
                    let _ = c.write_all(&body[12..]);
                } else if let Some(port) = s.binds.get(&realm).copied() {
                    drop(s);
                    let mut echo = format!("{port}:").into_bytes();
                    echo.extend_from_slice(&body[12..]);
                    o.send(&realm_pkt(0x10, realm, &echo));
                }
            }
            0x12 if body.len() >= 12 => {
                let realm = be(4);
                let mut s = st.lock().unwrap();
                s.discs.push(realm);
                if let Some(c) = s.conns.remove(&realm) {
                    let _ = c.shutdown(std::net::Shutdown::Both);
                }
                drop(s);
                o.send(&[]);
            }
            _ => o.send(&[]),
        }
    }
}

/// Forwarded TCP server → client, as PTCP payloads; DISC when the server closes.
fn pump_back(mut conn: std::net::TcpStream, realm: u32, out: Arc<Mutex<Out>>) {
    use std::io::Read;
    let mut buf = [0u8; 1200];
    loop {
        match conn.read(&mut buf) {
            Ok(0) | Err(_) => break,
            Ok(n) => out.lock().unwrap().send(&realm_pkt(0x10, realm, &buf[..n])),
        }
    }
    out.lock().unwrap().send(&realm_pkt(0x12, realm, b"DISC"));
}
