//! DH requests (`DHGET`/`DHPOST` over UDP, WSSE auth) and their HTTP-like responses.
//!
//! Ported from dh-p2p (`src/dh.rs`), MIT, © khoanguyen-3fc. See `p2p/mod.rs`.

use std::time::{SystemTime, UNIX_EPOCH};

use base64::Engine;
use sha1::{Digest, Sha1};

use super::P2pError;

/// Public client credentials of the easy4ip cloud, recovered from the official clients
/// (they identify the *application*, not the user: they are the same for everyone).
pub const EASY4IP_SERVER: &str = "www.easy4ipcloud.com:8800";
pub const EASY4IP_USERNAME: &str = "cba1b29e32cb17aa46b8ff9e73c7f40b";
pub const EASY4IP_USERKEY: &str = "996103384cdf19179e19243e959bbf8b";

/// Builds one request datagram. `body: Some` makes it a `DHPOST`.
pub fn build_request(path: &str, body: Option<&str>, cseq: u32, nonce: u32, created: &str) -> String {
    let method = if body.is_some() { "DHPOST" } else { "DHGET" };
    let digest = wsse_digest(nonce, created, EASY4IP_USERNAME, EASY4IP_USERKEY);
    format!(
        "{method} {path} HTTP/1.1\r\n\
         CSeq: {cseq}\r\n\
         Authorization: WSSE profile=\"UsernameToken\"\r\n\
         X-WSSE: UsernameToken Username=\"{EASY4IP_USERNAME}\", PasswordDigest=\"{digest}\", \
         Nonce=\"{nonce}\", Created=\"{created}\"\r\n\r\n{}",
        body.unwrap_or("")
    )
}

/// `base64(sha1("{nonce}{created}DHP2P:{user}:{key}"))`.
pub fn wsse_digest(nonce: u32, created: &str, user: &str, key: &str) -> String {
    let hash = Sha1::digest(format!("{nonce}{created}DHP2P:{user}:{key}").as_bytes());
    base64::engine::general_purpose::STANDARD.encode(hash)
}

/// UTC time as `YYYY-MM-DDTHH:MM:SSZ` (what chrono's `to_rfc3339_opts(Secs, true)` gives).
pub fn iso8601_utc(t: SystemTime) -> String {
    let secs = t.duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0) as i64;
    let (days, rem) = (secs.div_euclid(86_400), secs.rem_euclid(86_400));
    // Howard Hinnant's civil_from_days.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!("{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}Z", rem / 3600, rem % 3600 / 60, rem % 60)
}

#[derive(Debug, Clone)]
pub struct Response {
    pub code: u16,
    pub status: String,
    pub body: String,
}

impl Response {
    /// Text of the first `<name>…</name>` element in the body.
    pub fn tag(&self, name: &str) -> Option<&str> {
        tag(&self.body, name)
    }

    /// Like [`Response::tag`], but a missing element is a protocol error.
    pub fn need(&self, name: &str, step: &str) -> Result<&str, P2pError> {
        self.tag(name).filter(|v| !v.is_empty()).ok_or_else(|| {
            P2pError::Protocol(format!("la respuesta a {step} no trae <{name}>"))
        })
    }
}

/// True if the datagram looks like a DH response (and not, say, a PTCP packet).
pub fn is_response(data: &[u8]) -> bool {
    data.starts_with(b"HTTP/")
}

pub fn parse_response(data: &[u8]) -> Result<Response, P2pError> {
    let text = String::from_utf8_lossy(data);
    let (head, body) = text.split_once("\r\n\r\n").unwrap_or((&text, ""));
    let status_line = head.lines().next().unwrap_or("");
    let mut parts = status_line.splitn(3, ' ');
    let version = parts.next().unwrap_or("");
    let code = parts.next().and_then(|c| c.parse::<u16>().ok());
    match (version.starts_with("HTTP/"), code) {
        (true, Some(code)) => Ok(Response {
            code,
            status: parts.next().unwrap_or("").trim().to_string(),
            body: body.to_string(),
        }),
        _ => Err(P2pError::Protocol(format!(
            "respuesta ilegible del servidor P2P: {:?}",
            status_line.chars().take(60).collect::<String>()
        ))),
    }
}

/// Text of the first `<name>…</name>` (or `<name attr…>…</name>`) element. No nesting,
/// entities or CDATA: the P2P servers only send flat, simple values.
pub fn tag<'a>(xml: &'a str, name: &str) -> Option<&'a str> {
    let open = format!("<{name}");
    let mut from = 0;
    while let Some(i) = xml[from..].find(&open) {
        let after = from + i + open.len();
        let rest = &xml[after..];
        // `<Agent>` must not match `<AgentAddr>`.
        match rest.chars().next() {
            Some('>') | Some(' ') => {
                let gt = after + rest.find('>')?;
                let close = format!("</{name}>");
                let end = xml[gt + 1..].find(&close)?;
                return Some(xml[gt + 1..gt + 1 + end].trim());
            }
            Some('/') if rest.starts_with("/>") => return Some(""),
            _ => from = after,
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn wsse_digest_matches_reference() {
        // Computed with Python: base64(sha1(b"1234" + b"2026-11-29T12:00:00Z" + b"DHP2P:u:k")).
        assert_eq!(wsse_digest(1234, "2026-11-29T12:00:00Z", "u", "k"), "9wefGB1ni2jL31O6PCgTltBOf8w=");
    }

    #[test]
    fn iso_dates() {
        assert_eq!(iso8601_utc(UNIX_EPOCH), "1970-01-01T00:00:00Z");
        let t = UNIX_EPOCH + Duration::from_secs(1_795_953_600); // 2026-11-29 12:00:00 UTC
        assert_eq!(iso8601_utc(t), "2026-11-29T12:00:00Z");
        let leap = UNIX_EPOCH + Duration::from_secs(951_825_599); // 2000-02-29 11:59:59
        assert_eq!(iso8601_utc(leap), "2000-02-29T11:59:59Z");
    }

    #[test]
    fn request_layout() {
        let r = build_request("/probe/p2psrv", None, 1, 42, "2026-11-29T12:00:00Z");
        assert!(r.starts_with("DHGET /probe/p2psrv HTTP/1.1\r\nCSeq: 1\r\n"), "{r}");
        assert!(r.contains("Nonce=\"42\", Created=\"2026-11-29T12:00:00Z\"\r\n\r\n"), "{r}");
        assert!(r.ends_with("\r\n\r\n"));
        let p = build_request("/x", Some("<body/>"), 2, 1, "t");
        assert!(p.starts_with("DHPOST /x HTTP/1.1\r\n") && p.ends_with("\r\n\r\n<body/>"), "{p}");
    }

    #[test]
    fn parses_responses() {
        let r = parse_response(
            b"HTTP/1.1 200 OK\r\nCSeq: 2\r\n\r\n<body><US>1.2.3.4:8800</US><Agent>5.6.7.8:9</Agent><AgentAddr>x</AgentAddr></body>",
        )
        .unwrap();
        assert_eq!((r.code, r.status.as_str()), (200, "OK"));
        assert_eq!(r.tag("US"), Some("1.2.3.4:8800"));
        assert_eq!(r.tag("Agent"), Some("5.6.7.8:9"));
        assert_eq!(r.tag("AgentAddr"), Some("x"));
        assert_eq!(r.tag("Token"), None);
        assert!(r.need("Token", "/relay/agent").unwrap_err().to_string().contains("<Token>"));

        let r = parse_response(b"HTTP/1.1 403 Forbidden Thing\r\nCSeq: 3\r\n\r\n").unwrap();
        assert_eq!((r.code, r.status.as_str(), r.body.as_str()), (403, "Forbidden Thing", ""));
        let r = parse_response(b"HTTP/1.1 100 Trying\r\n").unwrap();
        assert_eq!(r.code, 100);

        assert!(parse_response(b"PTCP\0\0\0\0").is_err());
        assert!(parse_response(b"HTTP/1.1 abc\r\n\r\n").is_err());
        assert!(!is_response(b"PTCP") && is_response(b"HTTP/1.1 200 OK"));
    }

    #[test]
    fn tag_edge_cases() {
        assert_eq!(tag("<a x=\"1\">v</a>", "a"), Some("v"));
        assert_eq!(tag("<Info></Info>", "Info"), Some(""));
        assert_eq!(tag("<Info/>", "Info"), Some(""));
        assert_eq!(tag("<a>unclosed", "a"), None);
        assert_eq!(tag("<ab>1</ab><a>2</a>", "a"), Some("2"));
    }
}
