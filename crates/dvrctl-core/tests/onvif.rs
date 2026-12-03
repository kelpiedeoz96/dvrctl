//! WS-Discovery against a fake responder on 127.0.0.1 (never probes the real LAN).

use dvrctl_testkit as common;

use std::net::Ipv4Addr;
use std::time::Duration;

use common::FakeOnvif;
use dvrctl_core::onvif;

#[tokio::test]
async fn discovers_fake_device_once() {
    let fake = FakeOnvif::start("DH-XVR-FAKE");
    let found = onvif::discover(fake.addr, Duration::from_millis(500)).await.unwrap();
    // Two probes (NVT + Device) and a stray reply, but a single device.
    assert_eq!(*fake.probes.lock().unwrap(), 2);
    assert_eq!(found.len(), 1, "{found:?}");
    let dev = &found[&Ipv4Addr::LOCALHOST];
    assert_eq!(dev.hardware.as_deref(), Some("DH-XVR-FAKE"));
    assert_eq!(dev.name.as_deref(), Some("Dahua"), "the stray reply must be ignored");
    assert_eq!(dev.xaddrs, vec!["http://127.0.0.1/onvif/device_service"]);
}

#[tokio::test]
async fn no_replies_is_empty_not_error() {
    // Bound but silent socket: nothing answers.
    let silent = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    let found = onvif::discover(silent.local_addr().unwrap(), Duration::from_millis(200)).await.unwrap();
    assert!(found.is_empty());
}

#[tokio::test]
async fn send_failure_is_a_clean_error() {
    let err = onvif::discover("127.0.0.1:0".parse().unwrap(), Duration::from_millis(200))
        .await
        .unwrap_err();
    assert!(format!("{err:#}").contains("Probe"), "{err:#}");
}

#[tokio::test]
async fn scan_report_merges_and_judges() {
    use dvrctl_core::discover::{self, OnvifOutcome, ScanOptions, Verdict};
    // Loopback only.
    let fake = FakeOnvif::start("DH-XVR-FAKE");
    let opts = ScanOptions {
        timeout: Duration::from_millis(300),
        concurrency: 8,
        onvif: Some((fake.addr, Duration::from_millis(400))),
    };
    let report = discover::scan("127.0.0.1/32".parse().unwrap(), &opts).await.unwrap();
    assert_eq!(report.onvif, OnvifOutcome::Done { responders: 1 });
    assert_eq!(report.hosts.len(), 1);
    let h = &report.hosts[0];
    assert_eq!(h.model(), Some("DH-XVR-FAKE"));
    assert_eq!(h.verdict(), Verdict::Yes);

    // Oversized networks are refused before scanning anything.
    let err = discover::scan("10.0.0.0/8".parse().unwrap(), &opts).await.unwrap_err();
    assert!(err.to_string().contains("máximo"));
}
