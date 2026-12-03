//! Dahua API client against the fake server (127.0.0.1 only).

use dvrctl_testkit as common;

use std::net::Ipv4Addr;

use common::{Behavior, FakeDahua};
use dvrctl_core::dahua::{ApiError, Client};

fn client(fake: &FakeDahua, password: &str) -> Client {
    Client::new("127.0.0.1", fake.port, "admin", password).unwrap()
}

#[tokio::test]
async fn digest_auth_works() {
    let fake = FakeDahua::start("admin", "clave123");
    let model = client(&fake, "clave123").device_type().await.unwrap();
    assert_eq!(model, "DH-XVR-FAKE");
    let reqs = fake.requests();
    assert_eq!(reqs.len(), 2, "challenge + authenticated request");
    assert!(!reqs[0].had_auth);
    assert!(reqs[1].authorized);
}

#[tokio::test]
async fn wrong_password_fails_without_retrying() {
    let fake = FakeDahua::start("admin", "clave123");
    let err = client(&fake, "mala").device_type().await.unwrap_err();
    assert!(matches!(err, ApiError::Auth { .. }), "{err}");
    assert!(err.to_string().contains("bloquea"), "{err}");
    // Only one authenticated attempt: Dahua locks accounts after a few failures.
    let attempts = fake.requests().iter().filter(|r| r.had_auth).count();
    assert_eq!(attempts, 1);
}

#[tokio::test]
async fn wrong_password_stops_channel_detection() {
    let fake = FakeDahua::with("admin", "clave123", Behavior { collect: None, ..Default::default() });
    let err = client(&fake, "mala").channel_count().await.unwrap_err();
    assert!(matches!(err, ApiError::Auth { .. }));
    assert_eq!(fake.requests().iter().filter(|r| r.had_auth).count(), 1);
}

#[tokio::test]
async fn detects_channels() {
    let fake = FakeDahua::start("admin", "x");
    assert_eq!(client(&fake, "x").channel_count().await.unwrap(), 4);
}

#[tokio::test]
async fn detects_channels_via_channel_title_fallback() {
    let fake = FakeDahua::with("admin", "x", Behavior { collect: None, titles: 8, ..Default::default() });
    assert_eq!(client(&fake, "x").channel_count().await.unwrap(), 8);
}

#[tokio::test]
async fn channel_detection_failure_suggests_flag() {
    let fake = FakeDahua::with("admin", "x", Behavior { collect: None, titles: 0, ..Default::default() });
    let err = client(&fake, "x").channel_count().await.unwrap_err();
    assert!(err.to_string().contains("--channels"), "{err}");
}

#[tokio::test]
async fn reads_network_config() {
    let fake = FakeDahua::start("admin", "x");
    let net = client(&fake, "x").network_config().await.unwrap();
    assert_eq!(net.ip, Ipv4Addr::new(127, 0, 0, 1));
    assert_eq!(net.mask, Ipv4Addr::new(255, 0, 0, 0));
    assert!(net.dhcp);
}

#[tokio::test]
async fn sets_static_ip() {
    let fake = FakeDahua::start("admin", "x");
    client(&fake, "x")
        .set_static_ip(
            "eth0",
            Ipv4Addr::new(127, 0, 0, 2),
            Ipv4Addr::new(255, 0, 0, 0),
            Ipv4Addr::new(127, 0, 0, 254),
        )
        .await
        .unwrap();
    assert_eq!(
        fake.set_config_calls(),
        vec![
            "/cgi-bin/configManager.cgi?action=setConfig&Network.eth0.DhcpEnable=false\
             &Network.eth0.IPAddress=127.0.0.2&Network.eth0.SubnetMask=255.0.0.0\
             &Network.eth0.DefaultGateway=127.0.0.254"
                .to_string()
        ]
    );
}

#[tokio::test]
async fn set_ip_rejected_is_an_error() {
    let fake = FakeDahua::with("admin", "x", Behavior { set_reply: "Error\r\n".into(), ..Default::default() });
    let err = client(&fake, "x")
        .set_static_ip("eth0", Ipv4Addr::new(127, 0, 0, 2), Ipv4Addr::new(255, 0, 0, 0), Ipv4Addr::new(127, 0, 0, 254))
        .await
        .unwrap_err();
    assert!(err.to_string().contains("rechazó"), "{err}");
}

#[tokio::test]
async fn connection_refused_has_helpful_message() {
    // Bind and drop to get a closed local port.
    let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
    let err = Client::new("127.0.0.1", port, "admin", "x").unwrap().device_type().await.unwrap_err();
    assert!(matches!(err, ApiError::Connect { .. }), "{err}");
    assert!(err.to_string().contains("no se pudo conectar"), "{err}");
}

#[tokio::test]
async fn probe_by_domain_name() {
    // "localhost" exercises the name-resolution path used for remote devices (domain/DDNS).
    let fake = FakeDahua::start("admin", "x");
    let info = dvrctl_core::probe::probe("localhost", fake.port, "admin", "x", None).await.unwrap();
    let expected = dvrctl_core::probe::DeviceInfo {
        model: "DH-XVR-FAKE".into(),
        channels: 4,
        serial: Some(dvrctl_testkit::p2p::SERIAL.into()),
    };
    assert_eq!(info, expected);
}

#[tokio::test]
async fn probe_without_serial_support_still_works() {
    let fake = FakeDahua::with("admin", "x", Behavior { serial: None, ..Default::default() });
    let info = dvrctl_core::probe::probe("127.0.0.1", fake.port, "admin", "x", None).await.unwrap();
    assert_eq!((info.channels, info.serial), (4, None));
}

#[tokio::test]
async fn probe_wrong_password_single_attempt() {
    let fake = FakeDahua::start("admin", "x");
    let err = dvrctl_core::probe::probe("127.0.0.1", fake.port, "admin", "mala", None).await.unwrap_err();
    assert!(matches!(err, ApiError::Auth { .. }));
    assert_eq!(fake.requests().iter().filter(|r| r.had_auth).count(), 1);
}

#[tokio::test]
async fn probe_with_manual_channels_skips_detection() {
    let fake = FakeDahua::with("admin", "x", Behavior { collect: None, titles: 0, ..Default::default() });
    let info = dvrctl_core::probe::probe("127.0.0.1", fake.port, "admin", "x", Some(16)).await.unwrap();
    assert_eq!(info.channels, 16);
    assert!(fake.authorized_targets().iter().all(|t| !t.contains("getCollect")));
}
