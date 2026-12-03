//! Dahua RTSP: URLs, and a minimal `DESCRIBE` client to learn what a stream carries (video
//! codec, and whether it has audio) without playing it.

use std::time::Duration;

use reqwest::StatusCode;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

use crate::config::Device;
use crate::dahua::{ApiError, ApiResult};
use crate::digest;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stream {
    Main,
    Sub,
}

impl Stream {
    pub fn subtype(self) -> u8 {
        match self {
            Stream::Main => 0,
            Stream::Sub => 1,
        }
    }
    pub fn label(self) -> &'static str {
        match self {
            Stream::Main => "principal",
            Stream::Sub => "sub",
        }
    }
}

/// `rtsp://user:pass@host:port/cam/realmonitor?channel=N&subtype=S`, with user and password
/// percent-encoded so characters like `@`, `:` or `#` in the password don't break the URL.
pub fn url(device: &Device, password: &str, channel: u32, stream: Stream) -> String {
    format!(
        "rtsp://{}:{}@{}:{}/cam/realmonitor?channel={channel}&subtype={}",
        encode_userinfo(&device.user),
        encode_userinfo(password),
        device.host,
        device.rtsp_port,
        stream.subtype()
    )
}

/// Percent-encodes everything except RFC 3986 unreserved characters.
pub(crate) fn encode_userinfo(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || b"-._~".contains(&b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// What one RTSP stream carries, from its SDP: codec names like `H264/90000`, `PCMA/8000`
/// or `MPEG4-GENERIC/16000` (AAC).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StreamInfo {
    pub video: Option<String>,
    pub audio: Option<String>,
}

impl StreamInfo {
    pub fn has_audio(&self) -> bool {
        self.audio.is_some()
    }
}

/// Friendly codec name: `PCMA/8000` → `G.711 A-law 8 kHz`, `MPEG4-GENERIC/16000` → `AAC 16 kHz`.
pub fn codec_label(codec: &str) -> String {
    let (name, rate) = codec.split_once('/').unwrap_or((codec, ""));
    let rate = rate.split('/').next().unwrap_or("");
    let khz = rate.parse::<u32>().ok().filter(|r| *r != 90000).map(|r| {
        if r % 1000 == 0 { format!(" {} kHz", r / 1000) } else { format!(" {:.1} kHz", r as f64 / 1000.0) }
    });
    let pretty = match name.to_ascii_uppercase().as_str() {
        "PCMA" => "G.711 A-law".to_string(),
        "PCMU" => "G.711 µ-law".to_string(),
        "MPEG4-GENERIC" | "MP4A-LATM" => "AAC".to_string(),
        "H264" => "H.264".to_string(),
        "H265" => "H.265".to_string(),
        other => other.to_string(),
    };
    format!("{pretty}{}", khz.unwrap_or_default())
}

/// Reads the first video and audio media of an SDP. Static payload types without
/// `a=rtpmap` (0 = PCMU, 8 = PCMA) are understood too.
pub fn parse_sdp(sdp: &str) -> StreamInfo {
    #[derive(PartialEq)]
    enum Kind {
        Video,
        Audio,
        Other,
    }
    let mut info = StreamInfo::default();
    let mut kind = Kind::Other;
    let mut pt = String::new();
    fn set(info: &mut StreamInfo, kind: &Kind, codec: String) {
        let slot = match kind {
            Kind::Video => &mut info.video,
            Kind::Audio => &mut info.audio,
            Kind::Other => return,
        };
        if slot.is_none() {
            *slot = Some(codec);
        }
    }
    for line in sdp.lines().map(str::trim) {
        if let Some(media) = line.strip_prefix("m=") {
            let mut f = media.split_whitespace();
            kind = match f.next() {
                Some("video") => Kind::Video,
                Some("audio") => Kind::Audio,
                _ => Kind::Other,
            };
            pt = f.nth(2).unwrap_or("").to_string();
            match pt.as_str() {
                "0" => set(&mut info, &kind, "PCMU/8000".into()),
                "8" => set(&mut info, &kind, "PCMA/8000".into()),
                _ => {}
            }
        } else if let Some(map) = line.strip_prefix("a=rtpmap:")
            && let Some((p, codec)) = map.split_once(char::is_whitespace)
            && p == pt
        {
            // A real rtpmap wins over the static guess.
            match kind {
                Kind::Video => info.video = Some(codec.trim().to_string()),
                Kind::Audio => info.audio = Some(codec.trim().to_string()),
                Kind::Other => {}
            }
        }
    }
    info
}

/// Asks the device what `channel`/`stream` carries (RTSP `DESCRIBE`, digest auth), without
/// playing it. One authenticated attempt: a wrong password is `ApiError::Auth` and must not be
/// retried (Dahua locks the account). For several channels use [`Describer`], which keeps
/// one connection.
pub async fn describe(
    host: &str,
    port: u16,
    user: &str,
    password: &str,
    channel: u32,
    stream: Stream,
    timeout: Duration,
) -> ApiResult<StreamInfo> {
    Describer::new(host, port).describe(user, password, channel, stream, timeout).await
}

/// `DESCRIBE` of several channels, one after another. Dahua answers only one `DESCRIBE` per
/// RTSP connection (a second one gets `400 Bad Request`), so each query uses its own
/// connection, closed before the next one opens: never several at once through a P2P tunnel.
/// Each request is challenged and answered on its own (no nonce reuse, so no stale nonce can
/// count as a failed login).
pub struct Describer {
    host: String,
    port: u16,
    addr: String,
    conn: Option<TcpStream>,
    cseq: u32,
}

impl Describer {
    pub fn new(host: &str, port: u16) -> Self {
        Describer { host: host.to_string(), port, addr: format!("{host}:{port}"), conn: None, cseq: 0 }
    }

    pub async fn describe(
        &mut self,
        user: &str,
        password: &str,
        channel: u32,
        stream: Stream,
        timeout: Duration,
    ) -> ApiResult<StreamInfo> {
        self.conn = None;
        let result = match tokio::time::timeout(timeout, self.exchange(user, password, channel, stream)).await {
            Err(_) => Err(self.fail("no respondió a tiempo")),
            Ok(r) => r,
        };
        if let Some(c) = self.conn.take() {
            // Close with a reset (linger 0): through a P2P tunnel this tells it the client is
            // gone for good, so the device frees the connection at once. A plain FIN may be a
            // half-close and the tunnel would keep it open a few seconds; a quick series of
            // DESCRIBEs would then pile up connections on the device and starve the video.
            #[allow(deprecated)]
            let _ = c.set_linger(Some(Duration::ZERO));
            drop(c);
        }
        result
    }

    fn fail(&mut self, detail: &str) -> ApiError {
        self.conn = None;
        ApiError::Rtsp { addr: self.addr.clone(), detail: detail.to_string() }
    }

    async fn exchange(&mut self, user: &str, password: &str, channel: u32, stream: Stream) -> ApiResult<StreamInfo> {
        let (host, port, addr) = (self.host.clone(), self.port, self.addr.clone());
        let uri = format!("rtsp://{host}:{port}/cam/realmonitor?channel={channel}&subtype={}", stream.subtype());
        if self.conn.is_none() {
            let c = TcpStream::connect((host.as_str(), port))
                .await
                .map_err(|e| ApiError::Rtsp { addr: addr.clone(), detail: format!("no se pudo conectar ({e})") })?;
            self.conn = Some(c);
        }
        let Some(conn) = self.conn.as_mut() else { unreachable!("connected above") };
        self.cseq += 1;
        let first = rtsp_request(conn, &addr, &uri, self.cseq, None).await?;
        let resp = if first.status == 401 {
            let challenge = first
                .headers
                .iter()
                .filter(|(k, _)| k.eq_ignore_ascii_case("www-authenticate"))
                .find_map(|(_, v)| digest::parse_challenge(v))
                .ok_or_else(|| ApiError::Protocol(format!("{addr} pidió autenticación RTSP sin Digest")))?;
            let auth = digest::authorization(&challenge, user, password, "DESCRIBE", &uri, 1, &digest::new_cnonce())
                .map_err(|e| ApiError::Protocol(format!("{addr}: {e}")))?;
            self.cseq += 1;
            let resp = rtsp_request(conn, &addr, &uri, self.cseq, Some(&auth)).await?;
            if resp.status == 401 {
                return Err(ApiError::Auth { user: user.to_string(), addr });
            }
            resp
        } else {
            first
        };
        if resp.status != 200 {
            return Err(ApiError::Http {
                addr,
                path: format!("RTSP canal {channel} {}", stream.label()),
                status: StatusCode::from_u16(resp.status).unwrap_or(StatusCode::BAD_GATEWAY),
                body: String::new(),
            });
        }
        Ok(parse_sdp(&resp.body))
    }
}

struct RtspResponse {
    status: u16,
    headers: Vec<(String, String)>,
    body: String,
}

async fn rtsp_request(
    conn: &mut TcpStream,
    addr: &str,
    uri: &str,
    cseq: u32,
    auth: Option<&str>,
) -> ApiResult<RtspResponse> {
    let net = |e: std::io::Error| ApiError::Rtsp { addr: addr.to_string(), detail: format!("conexión cortada ({e})") };
    let mut req = format!("DESCRIBE {uri} RTSP/1.0\r\nCSeq: {cseq}\r\nAccept: application/sdp\r\nUser-Agent: dvrctl\r\n");
    if let Some(a) = auth {
        req.push_str(&format!("Authorization: {a}\r\n"));
    }
    req.push_str("\r\n");
    conn.write_all(req.as_bytes()).await.map_err(net)?;

    let mut buf = Vec::new();
    let mut chunk = [0u8; 2048];
    let head_end = loop {
        if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break i + 4;
        }
        if buf.len() > 64 * 1024 {
            return Err(ApiError::Protocol(format!("{addr}: respuesta RTSP demasiado grande")));
        }
        let n = conn.read(&mut chunk).await.map_err(net)?;
        if n == 0 {
            return Err(ApiError::Rtsp { addr: addr.to_string(), detail: "cerró la conexión sin responder".into() });
        }
        buf.extend_from_slice(&chunk[..n]);
    };
    let head = String::from_utf8_lossy(&buf[..head_end]).into_owned();
    let mut lines = head.split("\r\n");
    let status_line = lines.next().unwrap_or("");
    let status = status_line
        .strip_prefix("RTSP/1.0 ")
        .and_then(|r| r.get(..3))
        .and_then(|c| c.parse::<u16>().ok())
        .ok_or_else(|| ApiError::Protocol(format!("{addr}: no parece un servidor RTSP («{status_line}»)")))?;
    let headers: Vec<(String, String)> = lines
        .filter_map(|l| l.split_once(':'))
        .map(|(k, v)| (k.trim().to_string(), v.trim().to_string()))
        .collect();
    let len = headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("content-length"))
        .and_then(|(_, v)| v.parse::<usize>().ok())
        .unwrap_or(0)
        .min(64 * 1024);
    let mut body = buf[head_end..].to_vec();
    while body.len() < len {
        let n = conn.read(&mut chunk).await.map_err(net)?;
        if n == 0 {
            break;
        }
        body.extend_from_slice(&chunk[..n]);
    }
    body.truncate(len);
    Ok(RtspResponse { status, headers, body: String::from_utf8_lossy(&body).into_owned() })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_and_encodes() {
        let d = Device {
            name: "dvr-108".into(),
            host: "192.168.1.108".into(),
            user: "admin".into(),
            channels: 4,
            http_port: 80,
            rtsp_port: 554,
            model: None,
            serial: None,
            connect: None,
        };
        assert_eq!(
            url(&d, "abc123", 2, Stream::Sub),
            "rtsp://admin:abc123@192.168.1.108:554/cam/realmonitor?channel=2&subtype=1"
        );
        assert_eq!(
            url(&d, "p@ss:w#rd", 1, Stream::Main),
            "rtsp://admin:p%40ss%3Aw%23rd@192.168.1.108:554/cam/realmonitor?channel=1&subtype=0"
        );
    }

    #[test]
    fn sdp_of_a_dahua_with_and_without_audio() {
        let with = "v=0\r\nm=video 0 RTP/AVP 96\r\na=rtpmap:96 H264/90000\r\na=control:trackID=0\r\n\
                    m=audio 0 RTP/AVP 8\r\na=rtpmap:8 PCMA/8000\r\na=control:trackID=1\r\n\
                    m=application 0 RTP/AVP 107\r\na=rtpmap:107 vnd.onvif.metadata/90000\r\n";
        let i = parse_sdp(with);
        assert_eq!(i.video.as_deref(), Some("H264/90000"));
        assert_eq!(i.audio.as_deref(), Some("PCMA/8000"));
        assert!(i.has_audio());

        let without = "v=0\r\nm=video 0 RTP/AVP 98\r\na=rtpmap:98 H265/90000\r\n";
        assert_eq!(parse_sdp(without), StreamInfo { video: Some("H265/90000".into()), audio: None });

        // Static payload type without rtpmap, and AAC.
        assert_eq!(parse_sdp("m=audio 0 RTP/AVP 0\n").audio.as_deref(), Some("PCMU/8000"));
        let aac = "m=audio 0 RTP/AVP 97\na=rtpmap:97 MPEG4-GENERIC/16000/1\n";
        assert_eq!(parse_sdp(aac).audio.as_deref(), Some("MPEG4-GENERIC/16000/1"));
        assert_eq!(parse_sdp(""), StreamInfo::default());
    }

    #[test]
    fn codec_labels() {
        assert_eq!(codec_label("PCMA/8000"), "G.711 A-law 8 kHz");
        assert_eq!(codec_label("PCMU/8000"), "G.711 µ-law 8 kHz");
        assert_eq!(codec_label("MPEG4-GENERIC/16000/1"), "AAC 16 kHz");
        assert_eq!(codec_label("H264/90000"), "H.264");
        assert_eq!(codec_label("opus/48000/2"), "OPUS 48 kHz");
    }
}
