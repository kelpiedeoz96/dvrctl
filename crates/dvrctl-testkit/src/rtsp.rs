//! Fake Dahua RTSP server (127.0.0.1 only): answers `DESCRIBE` with digest auth and an SDP
//! whose audio track depends on the channel and stream. It never sends media.

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::{Arc, Mutex};

use crate::{NONCE, OPAQUE, REALM, Request, check_auth};

#[derive(Debug, Clone)]
pub struct RtspBehavior {
    /// (channel, subtype, codec) that carry audio, e.g. `(3, 0, "PCMA/8000")`.
    pub audio: Vec<(u32, u8, String)>,
    /// Channels that exist (others answer 404).
    pub channels: u32,
}

impl Default for RtspBehavior {
    fn default() -> Self {
        RtspBehavior { audio: Vec::new(), channels: 4 }
    }
}

struct State {
    user: String,
    password: String,
    behavior: RtspBehavior,
    requests: Vec<Request>,
    connections: usize,
    second_describes: usize,
}

pub struct FakeRtsp {
    pub port: u16,
    state: Arc<Mutex<State>>,
}

impl FakeRtsp {
    pub fn start(user: &str, password: &str, behavior: RtspBehavior) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind 127.0.0.1");
        let port = listener.local_addr().unwrap().port();
        let state = Arc::new(Mutex::new(State {
            user: user.into(),
            password: password.into(),
            behavior,
            requests: Vec::new(),
            connections: 0,
            second_describes: 0,
        }));
        let st = state.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let st = st.clone();
                st.lock().unwrap().connections += 1;
                std::thread::spawn(move || serve(stream, &st));
            }
        });
        FakeRtsp { port, state }
    }

    /// Every request (URI, whether it carried / passed digest auth).
    pub fn requests(&self) -> Vec<Request> {
        self.state.lock().unwrap().requests.clone()
    }

    /// Second DESCRIBEs on one connection (rejected with 400, as Dahua does).
    pub fn second_describes(&self) -> usize {
        self.state.lock().unwrap().second_describes
    }

    /// TCP connections accepted so far.
    pub fn connections(&self) -> usize {
        self.state.lock().unwrap().connections
    }

    /// Requests that carried credentials but failed (wrong password).
    pub fn failed_logins(&self) -> usize {
        self.requests().iter().filter(|r| r.had_auth && !r.authorized).count()
    }
}

/// Serves requests on one connection until the client closes it (RTSP keeps it open).
fn serve(mut stream: TcpStream, state: &Mutex<State>) {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 2048];
    // Like Dahua: one DESCRIBE answered per connection; another one gets 400 and the close.
    let mut described = false;
    loop {
        let end = loop {
            if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                break i + 4;
            }
            match stream.read(&mut chunk) {
                Ok(0) | Err(_) => return,
                Ok(n) => buf.extend_from_slice(&chunk[..n]),
            }
        };
        let head = String::from_utf8_lossy(&buf[..end]).to_string();
        buf.drain(..end);
        let mut lines = head.split("\r\n");
        let mut first = lines.next().unwrap_or("").split_whitespace();
        let method = first.next().unwrap_or("").to_string();
        let uri = first.next().unwrap_or("").to_string();
        let mut cseq = "0".to_string();
        let mut auth = None;
        for (k, v) in lines.filter_map(|l| l.split_once(':')) {
            if k.trim().eq_ignore_ascii_case("cseq") {
                cseq = v.trim().to_string();
            } else if k.trim().eq_ignore_ascii_case("authorization") {
                auth = Some(v.trim().to_string());
            }
        }

        let mut st = state.lock().unwrap();
        let authorized =
            auth.as_deref().is_some_and(|a| check_auth(a, &method, &uri, &st.user, &st.password, REALM));
        st.requests.push(Request { target: uri.clone(), had_auth: auth.is_some(), authorized });
        let query = uri.split_once('?').map(|(_, q)| q).unwrap_or("");
        let param = |k: &str| {
            query.split('&').find_map(|kv| kv.strip_prefix(&format!("{k}="))).and_then(|v| v.parse::<u32>().ok())
        };
        let (channel, subtype) = (param("channel").unwrap_or(0), param("subtype").unwrap_or(0));
        let reply = if !authorized {
            format!(
                "RTSP/1.0 401 Unauthorized\r\nCSeq: {cseq}\r\n\
                 WWW-Authenticate: Digest realm=\"{REALM}\", nonce=\"{NONCE}\", opaque=\"{OPAQUE}\", qop=\"auth\"\r\n\r\n"
            )
        } else if described {
            st.second_describes += 1;
            let r = format!("RTSP/1.0 400 Bad Request\r\nCSeq: {cseq}\r\n\r\n");
            drop(st);
            let _ = stream.write_all(r.as_bytes());
            return;
        } else if method != "DESCRIBE" {
            format!("RTSP/1.0 405 Method Not Allowed\r\nCSeq: {cseq}\r\n\r\n")
        } else if channel == 0 || channel > st.behavior.channels {
            format!("RTSP/1.0 404 Stream Not Found\r\nCSeq: {cseq}\r\n\r\n")
        } else {
            let mut sdp = "v=0\r\no=- 0 0 IN IP4 127.0.0.1\r\ns=Media Server\r\nt=0 0\r\n\
                           m=video 0 RTP/AVP 96\r\na=rtpmap:96 H264/90000\r\na=control:trackID=0\r\n"
                .to_string();
            if let Some((_, _, codec)) =
                st.behavior.audio.iter().find(|(c, s, _)| *c == channel && u32::from(*s) == subtype)
            {
                sdp.push_str(&format!("m=audio 0 RTP/AVP 97\r\na=rtpmap:97 {codec}\r\na=control:trackID=1\r\n"));
            }
            described = true;
            format!(
                "RTSP/1.0 200 OK\r\nCSeq: {cseq}\r\nContent-Type: application/sdp\r\nContent-Length: {}\r\n\r\n{sdp}",
                sdp.len()
            )
        };
        drop(st);
        if stream.write_all(reply.as_bytes()).is_err() {
            return;
        }
    }
}
