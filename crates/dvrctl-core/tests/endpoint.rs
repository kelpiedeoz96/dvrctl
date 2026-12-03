//! `endpoint::resolve` against the fake Dahua server and the fake P2P cloud, both on
//! 127.0.0.1.

use std::time::Duration;

use dvrctl_core::config::{Connect, Device};
use dvrctl_core::dahua::Client;
use dvrctl_core::endpoint::{self, Via, Why};
use dvrctl_core::p2p::{Route, TunnelOpts};
use dvrctl_core::probe;
use dvrctl_testkit::p2p::SERIAL;
use dvrctl_testkit::{Behavior, FakeDahua, FakeP2p, P2pBehavior};

fn opts(cloud: &FakeP2p) -> TunnelOpts {
    TunnelOpts {
        server: cloud.server.clone(),
        step_timeout: Duration::from_secs(2),
        punch_timeout: Duration::from_millis(300),
        ..TunnelOpts::default()
    }
}

/// A port with nothing listening.
fn closed_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port()
}

#[tokio::test]
async fn p2p_device_is_probed_through_the_tunnel() {
    let dahua = FakeDahua::start("admin", "s3creta");
    let cloud = FakeP2p::start(P2pBehavior { forward: vec![(80, dahua.port)], ..Default::default() });
    let d = Device {
        name: "remoto".into(),
        serial: Some(SERIAL.into()),
        connect: Some(Connect::P2p),
        ..Device::default()
    };
    let ep = endpoint::resolve(&d, &opts(&cloud)).await.unwrap();
    assert_eq!(ep.via, Via::P2p(Route::Relay));
    assert_eq!(ep.host, "127.0.0.1");
    assert!(ep.tunnel.is_some());

    // Digest auth, model, channels and serial, all over PTCP.
    let info = probe::probe(&ep.host, ep.http_port, "admin", "s3creta", None).await.unwrap();
    assert_eq!((info.model.as_str(), info.channels), ("DH-XVR-FAKE", 4));
    assert_eq!(info.serial.as_deref(), Some(SERIAL));
    assert!(cloud.bound_ports().contains(&80));

    let moved = ep.device(&d);
    assert_eq!((moved.host.as_str(), moved.http_port, moved.name.as_str()), ("127.0.0.1", ep.http_port, "remoto"));
}

#[tokio::test]
async fn auto_prefers_host_when_it_answers() {
    let dahua = FakeDahua::start("admin", "x");
    let d = Device {
        name: "casa".into(),
        host: "127.0.0.1".into(),
        http_port: dahua.port,
        serial: Some(SERIAL.into()),
        ..Device::default()
    };
    // No cloud at all: if it tried P2P it would fail.
    let o = TunnelOpts { server: "127.0.0.1:1".into(), step_timeout: Duration::from_millis(200), ..TunnelOpts::default() };
    let ep = endpoint::resolve(&d, &o).await.unwrap();
    assert_eq!((ep.via, ep.http_port), (Via::Local, dahua.port));
    assert_eq!(ep.why, Why::SerialMatches);
    assert!(ep.summary(&d).contains("coincide"), "{}", ep.summary(&d));
    // The check itself never sends credentials.
    let reqs = dahua.requests();
    assert!(!reqs.is_empty() && reqs.iter().all(|r| !r.had_auth), "{reqs:?}");
}

#[tokio::test]
async fn serial_is_read_without_credentials() {
    let dahua = FakeDahua::start("admin", "x");
    let sn = Client::serial_without_login("127.0.0.1", dahua.port, Duration::from_secs(2)).await.unwrap();
    assert_eq!(sn, SERIAL);
    assert!(dahua.requests().iter().all(|r| !r.had_auth));
    let odd = FakeDahua::with("admin", "x", Behavior { realm: "Dahua DVR".into(), ..Default::default() });
    let err = Client::serial_without_login("127.0.0.1", odd.port, Duration::from_secs(2)).await.unwrap_err();
    assert!(err.contains("Dahua DVR"), "{err}");
}

/// The saved IP answers, but it is another device (another network, same private IP): it must
/// not get the password, and the real one is reached by P2P.
#[tokio::test]
async fn auto_goes_p2p_when_the_host_has_another_serial() {
    let mine = FakeDahua::start("admin", "x");
    let stranger =
        FakeDahua::with("admin", "x", Behavior { realm: "Login to OTROSN999".into(), ..Default::default() });
    let cloud = FakeP2p::start(P2pBehavior { forward: vec![(stranger.port as u32, mine.port)], ..Default::default() });
    let d = Device {
        name: "casa".into(),
        host: "127.0.0.1".into(),
        http_port: stranger.port,
        serial: Some(SERIAL.into()),
        ..Device::default()
    };
    let ep = endpoint::resolve(&d, &opts(&cloud)).await.unwrap();
    assert!(matches!(ep.via, Via::P2p(_)), "{:?}", ep.via);
    assert_eq!(ep.why, Why::OtherSerial("OTROSN999".into()));
    assert_eq!(ep.why.short(), "SN distinto");
    let info = probe::probe(&ep.host, ep.http_port, "admin", "x", None).await.unwrap();
    assert_eq!(info.serial.as_deref(), Some(SERIAL));
    assert!(stranger.requests().iter().all(|r| !r.had_auth), "the stranger got credentials");
}

#[tokio::test]
async fn auto_goes_p2p_when_the_serial_cannot_be_checked() {
    let mine = FakeDahua::start("admin", "x");
    let odd = FakeDahua::with("admin", "x", Behavior { realm: "Login".into(), ..Default::default() });
    let cloud = FakeP2p::start(P2pBehavior { forward: vec![(odd.port as u32, mine.port)], ..Default::default() });
    let d = Device {
        name: "casa".into(),
        host: "127.0.0.1".into(),
        http_port: odd.port,
        serial: Some(SERIAL.into()),
        ..Device::default()
    };
    let ep = endpoint::resolve(&d, &opts(&cloud)).await.unwrap();
    assert!(matches!(ep.via, Via::P2p(_)));
    assert!(matches!(ep.why, Why::SerialUnknown(_)), "{:?}", ep.why);
    assert!(odd.requests().iter().all(|r| !r.had_auth));
}

#[tokio::test]
async fn auto_falls_back_to_p2p_when_host_is_unreachable() {
    let dahua = FakeDahua::start("admin", "x");
    let lan_port = closed_port();
    // Through P2P the device's own port is used (here the saved one, as on a real LAN).
    let cloud = FakeP2p::start(P2pBehavior { forward: vec![(lan_port as u32, dahua.port)], ..Default::default() });
    let d = Device {
        name: "casa".into(),
        host: "127.0.0.1".into(),
        http_port: lan_port,
        serial: Some(SERIAL.into()),
        ..Device::default()
    };
    let mut said = None;
    let ep = endpoint::resolve_notify(&d, &opts(&cloud), |why| said = Some(why.clone())).await.unwrap();
    assert!(matches!(ep.via, Via::P2p(_)));
    assert_eq!((ep.why.clone(), said), (Why::HostDown, Some(Why::HostDown)));
    assert!(ep.why.explain("127.0.0.1:1").starts_with("IP no responde"));
    assert_ne!(ep.http_port, d.http_port);
    let info = probe::probe(&ep.host, ep.http_port, "admin", "x", None).await.unwrap();
    assert_eq!(info.channels, 4);
}

#[tokio::test]
async fn auto_without_serial_stays_local() {
    let d = Device { name: "x".into(), host: "127.0.0.1".into(), http_port: closed_port(), ..Device::default() };
    let ep = endpoint::resolve(&d, &TunnelOpts { server: "127.0.0.1:1".into(), ..TunnelOpts::default() }).await.unwrap();
    assert_eq!(ep.via, Via::Local);
}

#[tokio::test]
async fn p2p_failure_names_the_device_and_serial() {
    let cloud = FakeP2p::start(P2pBehavior { online: false, ..Default::default() });
    let d = Device {
        name: "remoto".into(),
        host: "127.0.0.1".into(),
        http_port: closed_port(),
        serial: Some(SERIAL.into()),
        ..Device::default()
    };
    let err = endpoint::resolve(&d, &opts(&cloud)).await.err().unwrap();
    let msg = format!("{err:#}");
    assert!(msg.contains("remoto") && msg.contains(SERIAL) && msg.contains("IP no responde"), "{msg}");
}
