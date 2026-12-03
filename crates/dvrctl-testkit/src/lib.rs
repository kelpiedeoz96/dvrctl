//! Fake Dahua HTTP CGI server for tests. Listens only on 127.0.0.1, so tests never
//! reach real devices on the LAN.

#![allow(dead_code)]

pub mod p2p;
pub mod rtsp;
pub use p2p::{FakeP2p, P2pBehavior};
pub use rtsp::FakeRtsp;

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};

use md5::{Digest, Md5};

/// Digest realm by default: like real Dahua firmware, it carries the serial number.
pub const REALM: &str = "Login to FAKESN0001";
pub const NONCE: &str = "1234567890abcdef";
pub const OPAQUE: &str = "opaque-xyz";

#[derive(Debug, Clone)]
pub struct Request {
    pub target: String,
    /// The request carried an Authorization header (right or wrong).
    pub had_auth: bool,
    /// The Authorization header was valid.
    pub authorized: bool,
}

pub struct Behavior {
    /// `Some(n)`: getCollect answers `result=n`. `None`: getCollect fails with 400.
    pub collect: Option<u32>,
    /// Number of ChannelTitle entries (fallback detection).
    pub titles: u32,
    pub network: String,
    pub set_reply: String,
    /// `getSerialNo` answer; `None`: the firmware does not know it (400).
    pub serial: Option<String>,
    /// Digest realm of the 401 answers (real devices: `Login to <SN>`).
    pub realm: String,
}

impl Default for Behavior {
    fn default() -> Self {
        Behavior {
            collect: Some(4),
            titles: 4,
            network: "table.Network.DefaultInterface=eth0\r\n\
                      table.Network.eth0.DefaultGateway=127.0.0.254\r\n\
                      table.Network.eth0.DhcpEnable=true\r\n\
                      table.Network.eth0.IPAddress=127.0.0.1\r\n\
                      table.Network.eth0.PhysicalAddress=3c:ef:8c:00:00:01\r\n\
                      table.Network.eth0.SubnetMask=255.0.0.0\r\n"
                .to_string(),
            set_reply: "OK\r\n".to_string(),
            serial: Some(p2p::SERIAL.to_string()),
            realm: REALM.to_string(),
        }
    }
}

struct State {
    user: String,
    password: String,
    behavior: Behavior,
    requests: Vec<Request>,
}

pub struct FakeDahua {
    pub port: u16,
    state: Arc<Mutex<State>>,
}

impl FakeDahua {
    pub fn start(user: &str, password: &str) -> Self {
        Self::with(user, password, Behavior::default())
    }

    pub fn with(user: &str, password: &str, behavior: Behavior) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind 127.0.0.1");
        let port = listener.local_addr().unwrap().port();
        let state = Arc::new(Mutex::new(State {
            user: user.into(),
            password: password.into(),
            behavior,
            requests: Vec::new(),
        }));
        let st = state.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let st = st.clone();
                std::thread::spawn(move || handle(stream, &st));
            }
        });
        FakeDahua { port, state }
    }

    pub fn requests(&self) -> Vec<Request> {
        self.state.lock().unwrap().requests.clone()
    }

    /// Targets of requests that passed digest auth.
    pub fn authorized_targets(&self) -> Vec<String> {
        self.requests().into_iter().filter(|r| r.authorized).map(|r| r.target).collect()
    }

    pub fn set_config_calls(&self) -> Vec<String> {
        self.authorized_targets()
            .into_iter()
            .filter(|t| t.contains("action=setConfig"))
            .collect()
    }
}

fn md5_hex(s: &str) -> String {
    Md5::digest(s.as_bytes()).iter().map(|b| format!("{b:02x}")).collect()
}

/// Independent digest check (does not reuse dvrctl's implementation of the hash).
pub(crate) fn check_auth(header: &str, method: &str, target: &str, user: &str, password: &str, realm: &str) -> bool {
    let Some(params) = header.strip_prefix("Digest ") else { return false };
    let p = parse_params(params);
    let get = |k: &str| p.iter().find(|(key, _)| key == k).map(|(_, v)| v.as_str()).unwrap_or("");
    if get("username") != user || get("realm") != realm || get("nonce") != NONCE || get("uri") != target
        || get("opaque") != OPAQUE || get("qop") != "auth"
    {
        return false;
    }
    let ha1 = md5_hex(&format!("{user}:{realm}:{password}"));
    let ha2 = md5_hex(&format!("{method}:{target}"));
    let expected = md5_hex(&format!("{ha1}:{NONCE}:{}:{}:auth:{ha2}", get("nc"), get("cnonce")));
    get("response") == expected
}

fn handle(mut stream: TcpStream, state: &Mutex<State>) {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 1024];
    while !buf.windows(4).any(|w| w == b"\r\n\r\n") {
        match stream.read(&mut chunk) {
            Ok(0) | Err(_) => return,
            Ok(n) => buf.extend_from_slice(&chunk[..n]),
        }
    }
    let text = String::from_utf8_lossy(&buf).to_string();
    let mut lines = text.split("\r\n");
    let mut first = lines.next().unwrap_or("").split_whitespace();
    let method = first.next().unwrap_or("").to_string();
    let target = first.next().unwrap_or("").to_string();
    let auth = lines
        .filter_map(|l| l.split_once(':'))
        .find(|(k, _)| k.trim().eq_ignore_ascii_case("authorization"))
        .map(|(_, v)| v.trim().to_string());

    let mut st = state.lock().unwrap();
    let authorized = auth
        .as_deref()
        .is_some_and(|a| check_auth(a, &method, &target, &st.user, &st.password, &st.behavior.realm));
    st.requests.push(Request { target: target.clone(), had_auth: auth.is_some(), authorized });

    let (status, extra, body) = if !authorized {
        let realm = &st.behavior.realm;
        (
            "401 Unauthorized",
            format!(
                "WWW-Authenticate: Basic realm=\"{realm}\"\r\n\
                 WWW-Authenticate: Digest realm=\"{realm}\", qop=\"auth\", nonce=\"{NONCE}\", opaque=\"{OPAQUE}\"\r\n"
            ),
            String::new(),
        )
    } else {
        let b = &st.behavior;
        let bad = ("400 Bad Request", String::new(), "Error\r\nBad Request!\r\n".to_string());
        if target == "/cgi-bin/magicBox.cgi?action=getDeviceType" {
            ("200 OK", String::new(), "type=DH-XVR-FAKE\r\n".into())
        } else if target == "/cgi-bin/magicBox.cgi?action=getSerialNo" {
            match &b.serial {
                Some(sn) => ("200 OK", String::new(), format!("sn={sn}\r\n")),
                None => bad,
            }
        } else if target == "/cgi-bin/devVideoInput.cgi?action=getCollect" {
            match b.collect {
                Some(n) => ("200 OK", String::new(), format!("result={n}\r\n")),
                None => bad,
            }
        } else if target == "/cgi-bin/configManager.cgi?action=getConfig&name=ChannelTitle" {
            let body = (0..b.titles)
                .map(|i| format!("table.ChannelTitle[{i}].Name=CAM {}\r\n", i + 1))
                .collect();
            ("200 OK", String::new(), body)
        } else if target == "/cgi-bin/configManager.cgi?action=getConfig&name=Network" {
            ("200 OK", String::new(), b.network.clone())
        } else if target.starts_with("/cgi-bin/configManager.cgi?action=setConfig") {
            ("200 OK", String::new(), b.set_reply.clone())
        } else {
            ("404 Not Found", String::new(), "Error\r\n".into())
        }
    };
    drop(st);

    let resp = format!(
        "HTTP/1.1 {status}\r\n{extra}Content-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = stream.write_all(resp.as_bytes());
}

/// Fresh empty dir under the system temp dir (never the user's ~/.config).
pub fn temp_dir(tag: &str) -> PathBuf {
    static N: AtomicU32 = AtomicU32::new(0);
    let dir = std::env::temp_dir().join(format!(
        "dvrctl-test-{tag}-{}-{}",
        std::process::id(),
        N.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// Fake ONVIF device: answers every WS-Discovery Probe sent to it (unicast, 127.0.0.1 only)
/// with a ProbeMatch, plus a stray reply to someone else's probe that must be ignored.
pub struct FakeOnvif {
    pub addr: std::net::SocketAddr,
    pub probes: Arc<Mutex<u32>>,
}

impl FakeOnvif {
    pub fn start(hardware: &str) -> Self {
        let sock = std::net::UdpSocket::bind("127.0.0.1:0").expect("bind udp 127.0.0.1");
        let addr = sock.local_addr().unwrap();
        let probes = Arc::new(Mutex::new(0));
        let counter = probes.clone();
        let hardware = hardware.to_string();
        std::thread::spawn(move || {
            let mut buf = [0u8; 8192];
            while let Ok((n, from)) = sock.recv_from(&mut buf) {
                let text = String::from_utf8_lossy(&buf[..n]).to_string();
                let Some(id) = first_element(&text, "MessageID") else {
                    continue;
                };
                *counter.lock().unwrap() += 1;
                let _ = sock.send_to(probe_match("uuid:not-yours", "Otro", "X").as_bytes(), from);
                let _ = sock.send_to(b"basura que no es XML", from);
                let _ = sock.send_to(probe_match(&id, "Dahua", &hardware).as_bytes(), from);
            }
        });
        FakeOnvif { addr, probes }
    }
}

fn probe_match(relates_to: &str, name: &str, hardware: &str) -> String {
    format!(
        r#"<?xml version="1.0" encoding="utf-8"?><s:Envelope xmlns:s="http://www.w3.org/2003/05/soap-envelope" xmlns:d="http://schemas.xmlsoap.org/ws/2005/04/discovery" xmlns:a="http://schemas.xmlsoap.org/ws/2004/08/addressing"><s:Header><a:MessageID>uuid:reply</a:MessageID><a:RelatesTo>{relates_to}</a:RelatesTo></s:Header><s:Body><d:ProbeMatches><d:ProbeMatch><d:Types>dn:NetworkVideoTransmitter</d:Types><d:Scopes>onvif://www.onvif.org/name/{name} onvif://www.onvif.org/hardware/{hardware}</d:Scopes><d:XAddrs>http://127.0.0.1/onvif/device_service</d:XAddrs></d:ProbeMatch></d:ProbeMatches></s:Body></s:Envelope>"#
    )
}

/// Minimal `k=v, k="v"` parser, independent from dvrctl's, for checking Authorization headers.
fn parse_params(s: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let mut rest = s.trim();
    while let Some(eq) = rest.find('=') {
        let key = rest[..eq].trim().trim_start_matches(',').trim().to_ascii_lowercase();
        rest = rest[eq + 1..].trim_start();
        let value = if let Some(q) = rest.strip_prefix('"') {
            let end = q.find('"').unwrap_or(q.len());
            let v = q[..end].to_string();
            rest = q.get(end + 1..).unwrap_or("");
            v
        } else {
            let end = rest.find(',').unwrap_or(rest.len());
            let v = rest[..end].trim().to_string();
            rest = &rest[end..];
            v
        };
        rest = rest.trim_start().trim_start_matches(',').trim_start();
        out.push((key, value));
    }
    out
}

/// Text of the first `<prefix:Name>...</prefix:Name>` element (any namespace prefix).
fn first_element(xml: &str, local: &str) -> Option<String> {
    let start = xml.find(&format!(":{local}>")).or_else(|| xml.find(&format!("<{local}>")))?;
    let open_end = start + xml[start..].find('>')? + 1;
    let close = xml[open_end..].find("</")? + open_end;
    Some(xml[open_end..close].trim().to_string())
}
