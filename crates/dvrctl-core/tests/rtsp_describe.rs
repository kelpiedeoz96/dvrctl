//! RTSP `DESCRIBE` against the fake RTSP server on 127.0.0.1 (never a real device).

use std::time::Duration;

use dvrctl_core::dahua::ApiError;
use dvrctl_core::rtsp::{self, Stream};
use dvrctl_testkit::FakeRtsp;
use dvrctl_testkit::rtsp::RtspBehavior;

const T: Duration = Duration::from_secs(3);

#[tokio::test]
async fn finds_the_channel_with_audio_on_the_main_stream_only() {
    let fake = FakeRtsp::start(
        "admin",
        "s3creta",
        RtspBehavior { audio: vec![(3, 0, "PCMA/8000".into())], ..Default::default() },
    );
    let main3 = rtsp::describe("127.0.0.1", fake.port, "admin", "s3creta", 3, Stream::Main, T).await.unwrap();
    assert_eq!(main3.audio.as_deref(), Some("PCMA/8000"));
    assert_eq!(main3.video.as_deref(), Some("H264/90000"));
    let sub3 = rtsp::describe("127.0.0.1", fake.port, "admin", "s3creta", 3, Stream::Sub, T).await.unwrap();
    assert!(!sub3.has_audio());
    let main1 = rtsp::describe("127.0.0.1", fake.port, "admin", "s3creta", 1, Stream::Main, T).await.unwrap();
    assert!(!main1.has_audio());
    // One challenge + one authenticated request each, never a failed login.
    assert_eq!(fake.failed_logins(), 0);
    assert!(fake.requests().iter().all(|r| !r.target.contains("s3creta")));
}

#[tokio::test]
async fn wrong_password_is_one_auth_error() {
    let fake = FakeRtsp::start("admin", "s3creta", RtspBehavior::default());
    let err = rtsp::describe("127.0.0.1", fake.port, "admin", "mala", 1, Stream::Sub, T).await.unwrap_err();
    assert!(matches!(err, ApiError::Auth { .. }), "{err}");
    assert_eq!(fake.failed_logins(), 1);
}

#[tokio::test]
async fn missing_channel_and_closed_port_are_clear_errors() {
    let fake = FakeRtsp::start("admin", "x", RtspBehavior { channels: 2, ..Default::default() });
    let err = rtsp::describe("127.0.0.1", fake.port, "admin", "x", 9, Stream::Main, T).await.unwrap_err();
    assert!(err.to_string().contains("404") && err.to_string().contains("canal 9"), "{err}");

    let closed = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
    let err = rtsp::describe("127.0.0.1", closed, "admin", "x", 1, Stream::Main, T).await.unwrap_err();
    assert!(matches!(err, ApiError::Rtsp { .. }), "{err}");
    let msg = err.to_string();
    assert!(msg.contains("RTSP") && msg.contains("puerto RTSP") && !msg.contains("HTTP"), "{msg}");
}

#[tokio::test]
async fn many_channels_one_connection_each_in_series() {
    let fake = FakeRtsp::start(
        "admin",
        "x",
        RtspBehavior { audio: vec![(5, 0, "PCMA/8000".into())], channels: 8 },
    );
    let mut d = rtsp::Describer::new("127.0.0.1", fake.port);
    for ch in 1..=8 {
        for stream in [Stream::Main, Stream::Sub] {
            let info = d.describe("admin", "x", ch, stream, T).await.unwrap();
            assert_eq!(info.has_audio(), ch == 5 && stream == Stream::Main, "canal {ch} {stream:?}");
        }
    }
    // Dahua answers one DESCRIBE per connection: never send it a second one.
    assert_eq!(fake.second_describes(), 0);
    assert_eq!(fake.connections(), 16);
    assert_eq!(fake.failed_logins(), 0);
}
