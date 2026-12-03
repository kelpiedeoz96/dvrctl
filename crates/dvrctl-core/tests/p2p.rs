//! P2P tunnel against the fake cloud on 127.0.0.1 (never easy4ipcloud.com, never a real
//! device).

use std::time::Duration;

use dvrctl_core::p2p::{self, Mode, P2pError, Route, State, TunnelOpts};
use dvrctl_testkit::p2p::SERIAL;
use dvrctl_testkit::{FakeP2p, P2pBehavior};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

fn opts(fake: &FakeP2p, mode: Mode) -> TunnelOpts {
    TunnelOpts {
        mode,
        server: fake.server.clone(),
        step_timeout: Duration::from_secs(2),
        punch_timeout: Duration::from_millis(300),
        heartbeat: Duration::from_millis(100),
        idle_timeout: Duration::from_secs(3),
        bind_timeout: Duration::from_secs(2),
        drain_after_eof: Duration::from_millis(300),
        rto: Duration::from_millis(100),
        ..TunnelOpts::default()
    }
}

/// Sends `msg` through the tunnel port and returns what came back.
async fn roundtrip(port: u16, msg: &str) -> String {
    let mut s = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
    s.write_all(msg.as_bytes()).await.unwrap();
    let mut buf = vec![0u8; 256];
    let n = tokio::time::timeout(Duration::from_secs(3), s.read(&mut buf)).await.unwrap().unwrap();
    String::from_utf8_lossy(&buf[..n]).into_owned()
}

async fn eventually(what: &str, mut f: impl FnMut() -> bool) {
    for _ in 0..60 {
        if f() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("timed out waiting for: {what}");
}

#[tokio::test]
async fn relay_tunnel_carries_http_and_rtsp_in_one_session() {
    let fake = FakeP2p::start(P2pBehavior::default());
    let t = p2p::open(SERIAL, &opts(&fake, Mode::Relay)).await.unwrap();
    assert_eq!(t.route, Route::Relay);
    assert_ne!(t.http_port, t.rtsp_port);

    // Both at the same time, over the same PTCP session.
    let (a, b) = tokio::join!(
        roundtrip(t.rtsp_port, "OPTIONS rtsp://x RTSP/1.0\r\n\r\n"),
        roundtrip(t.http_port, "GET / HTTP/1.1\r\n\r\n"),
    );
    assert_eq!(a, "554:OPTIONS rtsp://x RTSP/1.0\r\n\r\n");
    assert_eq!(b, "80:GET / HTTP/1.1\r\n\r\n");
    assert_eq!(fake.bound_ports(), vec![80, 554]);

    // Closing the local connections tells the device (DISC per realm).
    eventually("2 DISC", || fake.discs() == 2).await;
    eventually("heartbeats", || fake.heartbeats() >= 2).await;
    assert_eq!(t.state(), State::Up);
    assert_eq!(t.out_of_order(), 0);

    assert!(fake.all_requests_had_wsse());
    let reqs = fake.requests();
    for expected in [
        "DHGET /probe/p2psrv".to_string(),
        format!("DHGET /online/p2psrv/{SERIAL}"),
        "DHGET /online/relay".into(),
        format!("DHGET /probe/device/{SERIAL}"),
        format!("DHPOST /device/{SERIAL}/p2p-channel"),
        "DHGET /relay/agent".into(),
        "DHPOST /relay/start/tok-fake-123".into(),
        format!("DHPOST /device/{SERIAL}/relay-channel"),
    ] {
        assert!(reqs.contains(&expected), "missing {expected} in {reqs:?}");
    }
}

#[tokio::test]
async fn listens_only_on_loopback() {
    let fake = FakeP2p::start(P2pBehavior::default());
    let t = p2p::open(SERIAL, &opts(&fake, Mode::Relay)).await.unwrap();
    // Find a non-loopback local address, if any, and check the port is closed there.
    let probe = std::net::UdpSocket::bind("0.0.0.0:0").unwrap();
    // (A UDP connect only picks the route; nothing is sent.)
    if probe.connect("192.0.2.1:9").is_ok()
        && let Ok(local) = probe.local_addr()
        && !local.ip().is_loopback()
        && !local.ip().is_unspecified()
    {
        let r = TcpStream::connect((local.ip(), t.rtsp_port)).await;
        assert!(r.is_err(), "tunnel reachable on {}", local.ip());
    }
}

#[tokio::test]
async fn auto_falls_back_to_relay_when_punching_fails() {
    let fake = FakeP2p::start(P2pBehavior::default());
    let t = p2p::open(SERIAL, &opts(&fake, Mode::Auto)).await.unwrap();
    assert_eq!(t.route, Route::Relay);
    assert_eq!(roundtrip(t.rtsp_port, "hola").await, "554:hola");
    let reqs = fake.requests();
    let handshakes = reqs.iter().filter(|r| r.ends_with("/relay-channel")).count();
    assert_eq!(handshakes, 1, "the relay session of the same handshake is reused: {reqs:?}");
}

#[tokio::test]
async fn direct_only_reports_punch_failure() {
    let fake = FakeP2p::start(P2pBehavior::default());
    let err = p2p::open(SERIAL, &opts(&fake, Mode::Direct)).await.err().unwrap();
    assert!(matches!(err, P2pError::PunchFailed(_)), "{err}");
    assert!(err.to_string().contains("relay"), "{err}");
}

#[tokio::test]
async fn unknown_serial_is_not_online() {
    let fake = FakeP2p::start(P2pBehavior { online: false, ..Default::default() });
    let err = p2p::open(SERIAL, &opts(&fake, Mode::Auto)).await.err().unwrap();
    assert!(matches!(err, P2pError::NotOnline { .. }), "{err}");
    let msg = err.to_string();
    assert!(msg.contains(SERIAL) && msg.contains("número de serie"), "{msg}");
}

#[tokio::test]
async fn p2p_auth_request_is_reported() {
    let fake = FakeP2p::start(P2pBehavior { channel_code: 403, ..Default::default() });
    let err = p2p::open(SERIAL, &opts(&fake, Mode::Auto)).await.err().unwrap();
    assert!(matches!(err, P2pError::AuthRequired), "{err}");
}

#[tokio::test]
async fn silent_server_times_out_with_useful_message() {
    let silent = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    let o = TunnelOpts {
        server: silent.local_addr().unwrap().to_string(),
        step_timeout: Duration::from_millis(300),
        ..TunnelOpts::default()
    };
    let err = p2p::open(SERIAL, &o).await.err().unwrap();
    let msg = err.to_string();
    assert!(matches!(err, P2pError::Timeout { .. }), "{msg}");
    assert!(msg.contains("/probe/p2psrv") && msg.contains("UDP"), "{msg}");
}

#[tokio::test]
async fn tunnel_goes_down_when_device_stops_answering() {
    let fake = FakeP2p::start(P2pBehavior { silent_after_sync: true, ..Default::default() });
    let mut o = opts(&fake, Mode::Relay);
    o.idle_timeout = Duration::from_millis(500);
    let mut t = p2p::open(SERIAL, &o).await.unwrap();
    let why = tokio::time::timeout(Duration::from_secs(3), t.wait_down()).await.unwrap();
    assert!(why.contains("dejó de responder"), "{why}");
    assert!(matches!(t.state(), State::Down(_)));
}

#[tokio::test]
async fn invalid_serial_never_touches_the_network() {
    let o = TunnelOpts { server: "127.0.0.1:1".into(), ..TunnelOpts::default() };
    let err = p2p::open("../etc/passwd", &o).await.err().unwrap();
    assert!(matches!(err, P2pError::InvalidSerial(_)), "{err}");
}

#[tokio::test]
async fn busy_local_port_is_a_clear_error() {
    let taken = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = taken.local_addr().unwrap().port();
    let o = TunnelOpts { rtsp_port: port, server: "127.0.0.1:1".into(), ..TunnelOpts::default() };
    let err = p2p::open(SERIAL, &o).await.err().unwrap();
    assert!(matches!(err, P2pError::Listen { .. }), "{err}");
    assert!(err.to_string().contains(&port.to_string()), "{err}");
}

#[tokio::test]
async fn reply_still_arrives_after_client_half_close() {
    // `printf … | nc` sends, then shuts down its write side and waits for the answer.
    let fake = FakeP2p::start(P2pBehavior::default());
    let mut o = opts(&fake, Mode::Relay);
    o.drain_after_eof = Duration::from_secs(2);
    let t = p2p::open(SERIAL, &o).await.unwrap();
    let mut s = TcpStream::connect(("127.0.0.1", t.rtsp_port)).await.unwrap();
    s.write_all(b"OPTIONS * RTSP/1.0\r\n\r\n").await.unwrap();
    s.shutdown().await.unwrap();
    let mut got = Vec::new();
    tokio::time::timeout(Duration::from_secs(5), s.read_to_end(&mut got)).await.unwrap().unwrap();
    assert_eq!(got, b"554:OPTIONS * RTSP/1.0\r\n\r\n");
}

/// Opens and closes 10 connections one after another, then 4 at the same time, all in the
/// same PTCP session (what `streams` and `view` do).
async fn many_connections(fake: &FakeP2p, t: &p2p::Tunnel) {
    for i in 0..10 {
        let msg = format!("DESCRIBE {i}");
        assert_eq!(roundtrip(t.rtsp_port, &msg).await, format!("554:{msg}"), "sequential #{i}");
    }
    let (a, b, c, d) = tokio::join!(
        roundtrip(t.rtsp_port, "a"),
        roundtrip(t.rtsp_port, "b"),
        roundtrip(t.http_port, "c"),
        roundtrip(t.rtsp_port, "d"),
    );
    assert_eq!([a, b, c, d], ["554:a", "554:b", "80:c", "554:d"].map(String::from));
    eventually("14 DISC", || fake.discs() >= 14).await;
    assert_eq!(t.state(), State::Up);
    assert_eq!(fake.bad_acks(), 0, "acks must never claim bytes that were not sent");
}

#[tokio::test]
async fn many_sequential_and_concurrent_connections_in_one_session() {
    let fake = FakeP2p::start(P2pBehavior::default());
    let t = p2p::open(SERIAL, &opts(&fake, Mode::Relay)).await.unwrap();
    many_connections(&fake, &t).await;
    assert_eq!(t.stats(), p2p::Stats::default(), "clean link: no loss at all");
}

#[tokio::test]
async fn lossy_relay_with_duplicates_still_works() {
    let fake = FakeP2p::start(P2pBehavior { loss_every: 7, dup_every: 5, ..Default::default() });
    let t = p2p::open(SERIAL, &opts(&fake, Mode::Relay)).await.unwrap();
    many_connections(&fake, &t).await;
    let (dropped, duplicated, _) = fake.link_stats();
    assert!(dropped > 0 && duplicated > 0, "the link really lost and duplicated packets");
    let st = t.stats();
    assert!(st.duplicates > 0 && st.retransmits > 0, "{st:?}");
}

/// A big transfer over a lossy relay arrives complete and in order (like an HD stream).
#[tokio::test]
async fn bulk_data_survives_loss_and_reordering() {
    // Local echo server standing in for the device's RTSP port.
    let echo = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let echo_port = echo.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for c in echo.incoming().flatten() {
            std::thread::spawn(move || {
                let mut r = c.try_clone().unwrap();
                let mut w = c;
                let _ = std::io::copy(&mut r, &mut w);
            });
        }
    });
    let fake = FakeP2p::start(P2pBehavior {
        forward: vec![(554, echo_port)],
        loss_every: 9,
        dup_every: 4,
        ..Default::default()
    });
    let mut o = opts(&fake, Mode::Relay);
    o.idle_timeout = Duration::from_secs(10);
    let t = p2p::open(SERIAL, &o).await.unwrap();

    let data: Vec<u8> = (0..300_000u32).map(|i| (i.wrapping_mul(2_654_435_761) >> 13) as u8).collect();
    let s = TcpStream::connect(("127.0.0.1", t.rtsp_port)).await.unwrap();
    let (mut rd, mut wr) = s.into_split();
    let to_send = data.clone();
    let writer = tokio::spawn(async move {
        for chunk in to_send.chunks(3000) {
            wr.write_all(chunk).await.unwrap();
        }
        wr
    });
    let mut got = vec![0u8; data.len()];
    tokio::time::timeout(Duration::from_secs(30), rd.read_exact(&mut got)).await.unwrap().unwrap();
    let _wr = writer.await.unwrap();
    assert!(got == data, "data corrupted or reordered");
    assert_eq!(t.state(), State::Up);
    assert_eq!(fake.bad_acks(), 0);
    assert!(fake.link_stats().0 > 0);
}

#[tokio::test]
async fn reset_client_is_closed_on_the_device_at_once() {
    // A client that closes with a reset (like rtsp::Describer) is gone for good: the realm
    // must be freed without waiting for the half-close drain, or quick series of DESCRIBEs
    // pile up connections on the device.
    let fake = FakeP2p::start(P2pBehavior::default());
    let mut o = opts(&fake, Mode::Relay);
    o.drain_after_eof = Duration::from_secs(30);
    let t = p2p::open(SERIAL, &o).await.unwrap();
    for i in 1..=3 {
        let mut s = TcpStream::connect(("127.0.0.1", t.rtsp_port)).await.unwrap();
        s.write_all(b"DESCRIBE x").await.unwrap();
        let mut buf = vec![0u8; 64];
        let n = tokio::time::timeout(Duration::from_secs(3), s.read(&mut buf)).await.unwrap().unwrap();
        assert_eq!(&buf[..n], b"554:DESCRIBE x");
        #[allow(deprecated)]
        s.set_linger(Some(Duration::ZERO)).unwrap();
        drop(s);
        eventually(&format!("{i} DISC right after the reset"), || fake.discs() == i).await;
    }
    assert_eq!(t.state(), State::Up);
}
