//! The P2P handshake: locate the device through the cloud and open a PTCP session,
//! either through a relay agent or directly to the device (UDP hole punching).
//!
//! Ported from dh-p2p (`src/dh.rs::p2p_handshake`), MIT, © khoanguyen-3fc. See `p2p/mod.rs`.

use std::net::{SocketAddr, SocketAddrV4};
use std::time::{Duration, Instant, SystemTime};

use tokio::net::UdpSocket;

use super::ptcp::{Body, Packet, Session};
use super::tunnel::{Mode, Route, TunnelOpts};
use super::wire::{self, Response};
use super::{P2pError, debug_enabled, random_u32};

/// A PTCP session ready to carry realms.
pub(crate) struct Link {
    pub sock: UdpSocket,
    pub peer: SocketAddr,
    pub session: Session,
    pub route: Route,
}

/// One UDP socket, *not* connected: datagrams are sent to an explicit peer and replies
/// from anyone else are dropped. (dh-p2p re-`connect()`s the socket instead, which loses
/// any datagram that arrives from the new peer before the switch.)
struct Udp {
    sock: UdpSocket,
    debug: bool,
    name: &'static str,
}

impl Udp {
    async fn bind(name: &'static str, debug: bool) -> Result<Udp, P2pError> {
        let sock = UdpSocket::bind("0.0.0.0:0")
            .await
            .map_err(|err| P2pError::Io { what: "no pude abrir un socket UDP".into(), err })?;
        Ok(Udp { sock, debug, name })
    }

    fn port(&self) -> u16 {
        self.sock.local_addr().map(|a| a.port()).unwrap_or(0)
    }

    async fn send(&self, peer: SocketAddr, data: &[u8]) -> Result<(), P2pError> {
        self.sock
            .send_to(data, peer)
            .await
            .map(|_| ())
            .map_err(|err| P2pError::Io { what: format!("no pude enviar a {peer}"), err })
    }

    /// Next datagram from `peer` accepted by `keep`, or `None` at `timeout`.
    async fn recv(
        &self,
        peer: SocketAddr,
        timeout: Duration,
        keep: impl Fn(&[u8]) -> bool,
    ) -> Result<Option<Vec<u8>>, P2pError> {
        let deadline = Instant::now() + timeout;
        let mut buf = vec![0u8; 65_536];
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            let (n, from) = match tokio::time::timeout(left, self.sock.recv_from(&mut buf)).await {
                Err(_) => return Ok(None),
                Ok(Err(err)) => {
                    return Err(P2pError::Io { what: format!("error leyendo de {peer}"), err });
                }
                Ok(Ok(r)) => r,
            };
            if from != peer {
                self.log(format!("ignoro {n} B de {from} (espero a {peer})"));
            } else if !keep(&buf[..n]) {
                self.log(format!("ignoro {n} B inesperados de {peer}"));
            } else {
                return Ok(Some(buf[..n].to_vec()));
            }
        }
    }

    fn log(&self, msg: String) {
        if self.debug {
            eprintln!("[p2p {}:{}] {msg}", self.name, self.port());
        }
    }
}

/// Handshake state: request counter and options.
struct Hs<'a> {
    serial: &'a str,
    opts: &'a TunnelOpts,
    cseq: u32,
}

impl Hs<'_> {
    async fn request(&mut self, udp: &Udp, peer: SocketAddr, path: &str, body: Option<&str>) -> Result<(), P2pError> {
        self.cseq += 1;
        let created = wire::iso8601_utc(SystemTime::now());
        let req = wire::build_request(path, body, self.cseq, random_u32() & 0x7fff_ffff, &created);
        udp.log(format!(">>> {peer}\n{req}"));
        udp.send(peer, req.as_bytes()).await
    }

    /// Next DH response from `peer`, whatever its code.
    async fn read(&self, udp: &Udp, peer: SocketAddr, step: &str) -> Result<Response, P2pError> {
        let data = udp
            .recv(peer, self.opts.step_timeout, wire::is_response)
            .await?
            .ok_or_else(|| timeout(step, peer, self.opts.step_timeout))?;
        let res = wire::parse_response(&data)?;
        udp.log(format!("<<< {peer} {} {}\n{}", res.code, res.status, res.body));
        Ok(res)
    }

    /// Request + response that must be a success.
    async fn call(&mut self, udp: &Udp, peer: SocketAddr, path: &str, body: Option<&str>) -> Result<Response, P2pError> {
        self.request(udp, peer, path, body).await?;
        let res = self.read(udp, peer, path).await?;
        self.check(res, path)
    }

    fn check(&self, res: Response, step: &str) -> Result<Response, P2pError> {
        match res.code {
            200..=299 => Ok(res),
            403 => Err(P2pError::AuthRequired),
            404 => Err(P2pError::NotOnline {
                serial: self.serial.to_string(),
                detail: format!("{step}: {} {}", res.code, res.status),
            }),
            code => Err(P2pError::Server { step: step.to_string(), code, status: res.status }),
        }
    }

    /// Next PTCP packet in order (a repeated one, retransmitted by the device, is skipped).
    async fn read_ptcp(&self, udp: &Udp, peer: SocketAddr, session: &mut Session, step: &str) -> Result<Packet, P2pError> {
        loop {
            if let Some(pkt) = session.pop() {
                udp.log(format!("<<< {peer} PTCP {}", pkt.body.summary()));
                return Ok(pkt);
            }
            let data = udp
                .recv(peer, self.opts.step_timeout, |d| d.starts_with(super::ptcp::MAGIC))
                .await?
                .ok_or_else(|| timeout(step, peer, self.opts.step_timeout))?;
            session.push(Packet::parse(&data)?);
        }
    }

    /// Next non-empty PTCP packet (acks are skipped).
    async fn read_ptcp_body(&self, udp: &Udp, peer: SocketAddr, session: &mut Session, step: &str) -> Result<Body, P2pError> {
        loop {
            let pkt = self.read_ptcp(udp, peer, session, step).await?;
            if !pkt.body.is_empty() {
                return Ok(pkt.body);
            }
        }
    }

    async fn send_ptcp(&self, udp: &Udp, peer: SocketAddr, session: &mut Session, body: Body) -> Result<(), P2pError> {
        let pkt = session.send(body);
        udp.log(format!(">>> {peer} PTCP {}", pkt.body.summary()));
        udp.send(peer, &pkt.serialize()).await
    }
}

fn timeout(step: &str, peer: SocketAddr, t: Duration) -> P2pError {
    P2pError::Timeout { step: step.to_string(), peer: peer.to_string(), secs: t.as_secs_f64() }
}

/// `host:port` from a server reply (or the options) to a socket address (IPv4: the
/// sockets are bound to 0.0.0.0).
async fn resolve(addr: &str) -> Result<SocketAddr, P2pError> {
    if let Ok(a) = addr.parse::<SocketAddrV4>() {
        return Ok(SocketAddr::V4(a));
    }
    let resolve_err = |err: String| P2pError::Resolve { host: addr.to_string(), err };
    let found = tokio::net::lookup_host(addr).await.map_err(|e| resolve_err(e.to_string()))?;
    found
        .into_iter()
        .find(SocketAddr::is_ipv4)
        .ok_or_else(|| resolve_err("sin dirección IPv4".into()))
}

/// Port + IPv4 of `addr`, every byte inverted (the attribute encoding used in the
/// hole-punching messages, which are STUN messages with all bytes inverted).
fn inverted_addr(addr: &str) -> Result<[u8; 6], P2pError> {
    let a: SocketAddrV4 = addr
        .parse()
        .map_err(|_| P2pError::Protocol(format!("dirección del equipo inválida: {addr:?}")))?;
    let mut out = [0u8; 6];
    out[..2].copy_from_slice(&a.port().to_be_bytes());
    out[2..].copy_from_slice(&a.ip().octets());
    Ok(out.map(|b| !b))
}

/// Runs the whole handshake. The relay session is always established first; unless the
/// mode is `Relay`, a direct route is then attempted (hole punching). In `Auto`, if that
/// fails, the already established relay session is used.
///
/// (Repeating the whole handshake in relay mode after a failed direct attempt does not
/// work: the device stays attached to the first relay session and never joins the new
/// agent.)
pub(crate) async fn handshake(serial: &str, opts: &TunnelOpts) -> Result<Link, P2pError> {
    let debug = debug_enabled();
    let mut hs = Hs { serial, opts, cseq: 0 };

    // `main` talks to the cloud and, in direct mode, later to the device itself (the
    // device learns this socket's public address from the p2p-channel request).
    let main = Udp::bind("main", debug).await?;
    let aux = Udp::bind("relay", debug).await?;
    let server = resolve(&opts.server).await?;

    hs.call(&main, server, "/probe/p2psrv", None).await?;
    let res = hs.call(&main, server, &format!("/online/p2psrv/{serial}"), None).await?;
    let p2psrv = resolve(res.need("US", "/online/p2psrv")?).await?;
    let res = hs.call(&main, server, "/online/relay", None).await?;
    let relay_srv = resolve(res.need("Address", "/online/relay")?).await?;

    hs.call(&aux, p2psrv, &format!("/probe/device/{serial}"), None).await?;

    let cid = crate::random_bytes::<8>();
    // dh-p2p formats each byte with `{:x}` (no zero padding); kept as is.
    let identify = cid.iter().map(|b| format!("{b:x}")).collect::<Vec<_>>().join(" ");
    let channel_path = format!("/device/{serial}/p2p-channel");
    hs.request(
        &main,
        server,
        &channel_path,
        Some(&format!(
            "<body><Identify>{identify}</Identify><IpEncrpt>true</IpEncrpt>\
             <LocalAddr>127.0.0.1:{}</LocalAddr><version>5.0.0</version></body>",
            main.port()
        )),
    )
    .await?;

    let res = hs.call(&aux, relay_srv, "/relay/agent", None).await?;
    let token = res.need("Token", "/relay/agent")?.to_string();
    let agent_str = res.need("Agent", "/relay/agent")?.to_string();
    let agent = resolve(&agent_str).await?;
    hs.call(&aux, agent, &format!("/relay/start/{token}"), Some("<body><Client>:0</Client></body>"))
        .await?;

    // Answer to p2p-channel (possibly preceded by "100 Trying").
    let mut res = hs.read(&main, server, &channel_path).await?;
    if res.code < 200 {
        res = hs.read(&main, server, &channel_path).await?;
    }
    let res = hs.check(res, &channel_path)?;
    let device_pub = res.tag("PubAddr").unwrap_or("").to_string();
    let device_local = res.tag("LocalAddr").unwrap_or("").to_string();

    let relay_path = format!("/device/{serial}/relay-channel");
    hs.request(&aux, server, &relay_path, Some(&format!("<body><agentAddr>{agent_str}</agentAddr></body>")))
        .await?;
    // The agent (not the server) answers, once the device has joined it.
    let res = hs.read(&aux, agent, &relay_path).await?;
    hs.check(res, &relay_path)?;

    let mut rs = Session::new();
    hs.send_ptcp(&aux, agent, &mut rs, Body::Sync).await?;
    hs.read_ptcp(&aux, agent, &mut rs, "PTCP sync (relay)").await?;

    if opts.mode == Mode::Relay {
        return Ok(Link { sock: aux.sock, peer: agent, session: rs, route: Route::Relay });
    }

    // Signature for the direct route, through the relay.
    hs.send_ptcp(&aux, agent, &mut rs, Body::Command(b"\x17\0\0\0\0\0\0\0\0\0\0\0".to_vec())).await?;
    let sign = match hs.read_ptcp_body(&aux, agent, &mut rs, "firma PTCP (0x17)").await? {
        Body::Command(c) if c.len() > 12 => c[12..].to_vec(),
        other => return Err(P2pError::Protocol(format!("firma inesperada: {}", other.summary()))),
    };
    // Acknowledge it, as the Python dh-p2p does.
    hs.send_ptcp(&aux, agent, &mut rs, Body::Empty).await?;

    let peers = Peers { device_pub: &device_pub, device_local: &device_local, cid };
    match direct(&hs, &main, &sign, peers).await {
        Ok((device, session)) => Ok(Link { sock: main.sock, peer: device, session, route: Route::Direct }),
        Err(e) => {
            // Any failure here means "direct did not work".
            let e = match e {
                P2pError::PunchFailed(_) => e,
                other => P2pError::PunchFailed(other.to_string()),
            };
            if opts.mode == Mode::Direct {
                return Err(e);
            }
            aux.log(format!("directo falló ({e}); sigo por relay"));
            // Once a signature was requested the device waits for it before carrying
            // data: authenticate over the relay session, as it would have been directly.
            sign_in(&hs, &aux, agent, &mut rs, &sign).await?;
            Ok(Link { sock: aux.sock, peer: agent, session: rs, route: Route::Relay })
        }
    }
}

/// `0x19 + sign` → `0x1a`, then `0x1b` → ack.
async fn sign_in(hs: &Hs<'_>, udp: &Udp, peer: SocketAddr, s: &mut Session, sign: &[u8]) -> Result<(), P2pError> {
    let mut auth = b"\x19\0\0\0\0\0\0\0\0\0\0\0".to_vec();
    auth.extend_from_slice(sign);
    hs.send_ptcp(udp, peer, s, Body::Command(auth)).await?;
    match hs.read_ptcp_body(udp, peer, s, "PTCP 0x19").await? {
        Body::Command(c) if c.first() == Some(&0x1a) => {}
        other => return Err(P2pError::Protocol(format!("el equipo respondió {} a la firma", other.summary()))),
    }
    hs.send_ptcp(udp, peer, s, Body::Command(b"\x1b\0\0\0\0\0\0\0\0\0\0\0".to_vec())).await?;
    let last = hs.read_ptcp(udp, peer, s, "PTCP 0x1b").await?;
    if !last.body.is_empty() {
        udp.log(format!("esperaba un ack tras 0x1b y llegó {}", last.body.summary()));
    }
    Ok(())
}

struct Peers<'a> {
    device_pub: &'a str,
    device_local: &'a str,
    cid: [u8; 8],
}

/// Direct route: punch through to the device and sign in with `sign`.
async fn direct(hs: &Hs<'_>, main: &Udp, sign: &[u8], p: Peers<'_>) -> Result<(SocketAddr, Session), P2pError> {
    let opts = hs.opts;
    let device = resolve(p.device_pub).await.map_err(|_| {
        P2pError::PunchFailed(format!("el servidor no dio la dirección pública del equipo ({:?})", p.device_pub))
    })?;
    let pub_bytes = inverted_addr(p.device_pub)?;
    let local_bytes = inverted_addr(p.device_local)?;
    let cid_inv = p.cid.map(|b| !b);
    let cookie = crate::random_bytes::<4>();
    let trans_id = crate::random_bytes::<12>();
    const ATTR_ADDR: &[u8] = b"\xff\xfb\xff\xf7\xff\xfe";

    // Inverted STUN Binding Request with ICE-CONTROLLING(cid) + address attributes.
    let req = [&b"\xff\xfe\xff\xe7"[..], &cookie, &trans_id, b"\x7f\xd5\xff\xf7", &cid_inv, ATTR_ADDR, &pub_bytes].concat();
    main.log(format!(">>> {device} punch 1"));
    main.send(device, &req).await?;
    let reply = main.recv(device, opts.punch_timeout, |d| d.len() >= 20).await?.ok_or_else(|| {
        P2pError::PunchFailed(format!(
            "{device} no respondió en {:.0} s; pasa en la misma LAN si el router no hace NAT loopback",
            opts.punch_timeout.as_secs_f64()
        ))
    })?;
    let rtrans_id = &reply[8..20];

    // Inverted Binding Success Response with ICE-CONTROLLED(cid) + the device's local
    // address. (dh-p2p's Python version does not invert this address; the Rust one, which
    // is consistent with the rest of the message, does.)
    let resp = [&b"\xfe\xfe\xff\xe7"[..], &cookie, rtrans_id, b"\x7f\xd6\xff\xf7", &cid_inv, ATTR_ADDR, &local_bytes].concat();
    main.send(device, &resp).await?;

    // The device sends a few more binding messages; dh-p2p reads exactly five. Read up
    // to five but don't hang if fewer come.
    for _ in 0..5 {
        let more = main.recv(device, Duration::from_secs(2), |d| !d.starts_with(super::ptcp::MAGIC)).await?;
        if more.is_none() {
            break;
        }
    }

    let mut ds = Session::new();
    hs.send_ptcp(main, device, &mut ds, Body::Sync).await?;
    match hs.read_ptcp(main, device, &mut ds, "PTCP sync (directo)").await?.body {
        Body::Sync => {}
        other => return Err(P2pError::PunchFailed(format!("el equipo respondió {} al sync", other.summary()))),
    }
    sign_in(hs, main, device, &mut ds, sign).await?;
    Ok((device, ds))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inverted_address_bytes() {
        // port 554 = 0x022a, 1.2.3.4, every byte inverted.
        assert_eq!(inverted_addr("1.2.3.4:554").unwrap(), [0xfd, 0xd5, 0xfe, 0xfd, 0xfc, 0xfb]);
        assert!(inverted_addr("").is_err());
        assert!(inverted_addr("host:1").is_err());
    }
}
