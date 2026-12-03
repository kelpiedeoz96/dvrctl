//! The tunnel: local TCP listeners on 127.0.0.1 whose connections are carried, each as a
//! PTCP "realm", inside **one** P2P session to the device's HTTP and RTSP ports.
//!
//! Ported from dh-p2p (`src/main.rs`, `src/process.rs`), MIT, © khoanguyen-3fc.
//! See `p2p/mod.rs`.

use std::collections::HashMap;
use std::net::{Ipv4Addr, SocketAddr};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream, UdpSocket};
use tokio::sync::{mpsc, oneshot, watch};
use tokio::task::{AbortHandle, JoinHandle};

use super::handshake::{Link, handshake};
use super::ptcp::{Body, Packet, Session};
use super::{P2pError, debug_enabled, random_u32, validate_serial, wire};

/// How to reach the device.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Mode {
    /// Direct first; if hole punching fails, relay.
    #[default]
    Auto,
    Direct,
    Relay,
}

/// The route the tunnel ended up using.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Route {
    Direct,
    Relay,
}

impl Route {
    pub fn label(self) -> &'static str {
        match self {
            Route::Direct => "directo",
            Route::Relay => "relay",
        }
    }
}

#[derive(Debug, Clone)]
pub struct TunnelOpts {
    pub mode: Mode,
    /// P2P cloud, `host:port`.
    pub server: String,
    /// Local ports on 127.0.0.1 (0 = pick a free one).
    pub http_port: u16,
    pub rtsp_port: u16,
    /// Ports on the device.
    pub remote_http_port: u16,
    pub remote_rtsp_port: u16,
    /// Timeout of each handshake step.
    pub step_timeout: Duration,
    /// How long to wait for the device during hole punching before falling back.
    pub punch_timeout: Duration,
    pub heartbeat: Duration,
    /// The tunnel is declared down after this long without any packet from the peer.
    pub idle_timeout: Duration,
    /// How long a new local connection waits for the device to accept it.
    pub bind_timeout: Duration,
    /// After a local client stops sending (EOF, maybe only a half-close like `nc`), how
    /// long to keep forwarding the device's reply before closing the realm.
    pub drain_after_eof: Duration,
    /// Retransmission timeout for our packets the device did not acknowledge (doubles on
    /// every try, up to 8×).
    pub rto: Duration,
    /// After this many retransmissions of one packet without an ack, the tunnel is down.
    pub max_retransmits: u32,
}

impl Default for TunnelOpts {
    fn default() -> Self {
        TunnelOpts {
            mode: Mode::Auto,
            server: server_from_env(),
            http_port: 0,
            rtsp_port: 0,
            remote_http_port: 80,
            remote_rtsp_port: 554,
            step_timeout: Duration::from_secs(8),
            punch_timeout: Duration::from_secs(5),
            heartbeat: Duration::from_secs(5),
            idle_timeout: Duration::from_secs(30),
            bind_timeout: Duration::from_secs(10),
            drain_after_eof: Duration::from_secs(5),
            rto: Duration::from_millis(600),
            max_retransmits: 8,
        }
    }
}

/// The P2P cloud: `DVRCTL_P2P_SERVER` (`host:port`, for tests against a fake cloud), else
/// easy4ip.
pub fn server_from_env() -> String {
    std::env::var("DVRCTL_P2P_SERVER")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| wire::EASY4IP_SERVER.to_string())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum State {
    Up,
    /// The session died; the reason is meant for the user.
    Down(String),
}

/// How lossy the path is (see `ptcp::Session`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Stats {
    /// Packets from the device that arrived ahead of a missing one.
    pub out_of_order: u64,
    /// Packets the device sent twice (dropped).
    pub duplicates: u64,
    /// Our packets sent again.
    pub retransmits: u64,
}

/// An open tunnel. Dropping it closes the listeners and every tunnelled connection.
pub struct Tunnel {
    pub http_port: u16,
    pub rtsp_port: u16,
    pub route: Route,
    state: watch::Receiver<State>,
    shared: Arc<Shared>,
    tasks: Vec<JoinHandle<()>>,
}

impl Tunnel {
    pub fn state(&self) -> State {
        self.state.borrow().clone()
    }

    /// A receiver that changes to [`State::Down`] when the session dies.
    pub fn subscribe(&self) -> watch::Receiver<State> {
        self.state.clone()
    }

    /// Waits until the session dies and returns why.
    pub async fn wait_down(&mut self) -> String {
        loop {
            if let State::Down(why) = &*self.state.borrow_and_update() {
                return why.clone();
            }
            if self.state.changed().await.is_err() {
                return "el túnel se cerró".into();
            }
        }
    }

    /// Packets that arrived out of order so far (debug statistic).
    pub fn out_of_order(&self) -> u64 {
        self.stats().out_of_order
    }

    /// Loss statistics of the session so far.
    pub fn stats(&self) -> Stats {
        self.shared
            .session
            .try_lock()
            .map(|s| Stats { out_of_order: s.out_of_order, duplicates: s.duplicates, retransmits: s.retransmits })
            .unwrap_or_default()
    }
}

impl Drop for Tunnel {
    fn drop(&mut self) {
        if self.shared.debug {
            let st = self.stats();
            eprintln!(
                "[p2p] cierro el túnel: {} fuera de orden, {} duplicados recibidos, {} retransmitidos",
                st.out_of_order, st.duplicates, st.retransmits
            );
        }
        for t in &self.tasks {
            t.abort();
        }
        self.shared.abort_clients();
    }
}

/// Opens a tunnel to the device with this serial number.
///
/// Listens on `127.0.0.1` only (never on other interfaces): the tunnel gives access to
/// the device to whoever can connect to it.
pub async fn open(serial: &str, opts: &TunnelOpts) -> Result<Tunnel, P2pError> {
    let serial = validate_serial(serial)?;
    let debug = debug_enabled();
    // Listen first: a busy port fails before talking to the cloud.
    let http = listen(opts.http_port).await?;
    let rtsp = listen(opts.rtsp_port).await?;

    let link = handshake(serial, opts).await?;

    let port_of = |l: &TcpListener| l.local_addr().map(|a| a.port()).unwrap_or(0);
    let (http_port, rtsp_port) = (port_of(&http), port_of(&rtsp));
    let Link { sock, peer, mut session, route } = link;
    // The handshake's commands are never resent.
    session.forget_unacked();
    let (state_tx, state) = watch::channel(State::Up);
    let shared = Arc::new(Shared {
        sock,
        peer,
        debug,
        bind_timeout: opts.bind_timeout,
        drain_after_eof: opts.drain_after_eof,
        session: tokio::sync::Mutex::new(session),
        realms: Mutex::new(HashMap::new()),
        clients: Mutex::new(Vec::new()),
        state_tx,
    });
    if debug {
        eprintln!("[p2p] sesión PTCP {} con {peer}", route.label());
    }

    let tasks = vec![
        tokio::spawn(reader(shared.clone(), opts.idle_timeout)),
        tokio::spawn(heartbeat(shared.clone(), opts.heartbeat)),
        tokio::spawn(retransmit(shared.clone(), opts.rto, opts.max_retransmits)),
        tokio::spawn(accept_loop(shared.clone(), http, opts.remote_http_port as u32)),
        tokio::spawn(accept_loop(shared.clone(), rtsp, opts.remote_rtsp_port as u32)),
    ];
    Ok(Tunnel { http_port, rtsp_port, route, state, shared, tasks })
}

async fn listen(port: u16) -> Result<TcpListener, P2pError> {
    TcpListener::bind((Ipv4Addr::LOCALHOST, port))
        .await
        .map_err(|err| P2pError::Listen { port, err })
}

struct Realm {
    /// Data from the device for this connection.
    tx: mpsc::Sender<Vec<u8>>,
    /// Fired when the device answers the Bind with `CONN`.
    connected: Option<oneshot::Sender<()>>,
}

struct Shared {
    sock: UdpSocket,
    peer: SocketAddr,
    debug: bool,
    bind_timeout: Duration,
    drain_after_eof: Duration,
    /// Async mutex held across the send so packets leave in counter order.
    session: tokio::sync::Mutex<Session>,
    realms: Mutex<HashMap<u32, Realm>>,
    clients: Mutex<Vec<AbortHandle>>,
    state_tx: watch::Sender<State>,
}

impl Shared {
    async fn send(&self, body: Body) -> std::io::Result<()> {
        let mut session = self.session.lock().await;
        let pkt = session.send(body);
        if self.debug && !matches!(pkt.body, Body::Empty | Body::Payload { .. }) {
            eprintln!("[p2p] >>> {}", pkt.body.summary());
        }
        let bytes = pkt.serialize();
        session.track(&pkt, bytes.clone(), Instant::now());
        self.sock.send_to(&bytes, self.peer).await.map(|_| ())
    }

    fn is_up(&self) -> bool {
        *self.state_tx.borrow() == State::Up
    }

    /// Marks the session dead (once) and closes every tunnelled connection.
    fn down(&self, why: String) {
        let changed = self.state_tx.send_if_modified(|s| {
            if *s == State::Up {
                *s = State::Down(why.clone());
                true
            } else {
                false
            }
        });
        if changed && self.debug {
            eprintln!("[p2p] túnel caído: {why}");
        }
        lock(&self.realms).clear();
        self.abort_clients();
    }

    fn abort_clients(&self) {
        for c in lock(&self.clients).drain(..) {
            c.abort();
        }
    }

    fn new_realm(&self, realm: Realm) -> u32 {
        let mut realms = lock(&self.realms);
        let id = loop {
            let id = random_u32();
            if id != 0 && !realms.contains_key(&id) {
                break id;
            }
        };
        realms.insert(id, realm);
        id
    }
}

/// Locks a std mutex, recovering from poisoning (the protected maps stay consistent).
fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// Device → local connections. Also the liveness detector.
async fn reader(shared: Arc<Shared>, idle: Duration) {
    let mut buf = vec![0u8; 65_536];
    loop {
        let (n, from) = match tokio::time::timeout(idle, shared.sock.recv_from(&mut buf)).await {
            Err(_) => {
                return shared.down(format!(
                    "el equipo dejó de responder ({} s sin paquetes)",
                    idle.as_secs_f64().round()
                ));
            }
            Ok(Err(e)) => return shared.down(format!("error de red en el túnel: {e}")),
            Ok(Ok(r)) => r,
        };
        if from != shared.peer {
            continue;
        }
        let pkt = match Packet::parse(&buf[..n]) {
            Ok(p) => p,
            Err(e) => {
                if shared.debug {
                    eprintln!("[p2p] ignoro datagrama: {e}");
                }
                continue;
            }
        };
        let got_data = !pkt.body.is_empty();
        let ready: Vec<Packet> = {
            let mut s = shared.session.lock().await;
            let (ooo, dup) = (s.out_of_order, s.duplicates);
            let sent = pkt.sent;
            s.push(pkt);
            if shared.debug && s.out_of_order != ooo {
                eprintln!("[p2p] fuera de orden: llegó sent={sent}, esperaba {} (total {})", s.expected(), s.out_of_order);
            }
            if shared.debug && s.duplicates != dup {
                eprintln!("[p2p] duplicado: sent={sent} ya recibido (total {})", s.duplicates);
            }
            std::iter::from_fn(|| s.pop()).collect()
        };
        // Every data packet is acknowledged, also repeated or early ones: the ack says which
        // byte we expect next, so the device retransmits exactly what we lack.
        if got_data && let Err(e) = shared.send(Body::Empty).await {
            return shared.down(format!("error de red en el túnel: {e}"));
        }
        for pkt in ready {
            handle(&shared, pkt.body).await;
        }
    }
}

/// One packet from the device, in order.
async fn handle(shared: &Shared, body: Body) {
    if shared.debug && !matches!(body, Body::Payload { .. } | Body::Empty) {
        eprintln!("[p2p] <<< {}", body.summary());
    }
    match body {
        Body::Status { realm, status } if status == "CONN" => {
            if let Some(tx) = lock(&shared.realms).get_mut(&realm).and_then(|r| r.connected.take()) {
                let _ = tx.send(());
            }
        }
        Body::Status { realm, .. } => {
            // DISC (or anything else): the device closed this connection.
            lock(&shared.realms).remove(&realm);
        }
        Body::Payload { realm, data } => {
            let tx = lock(&shared.realms).get(&realm).map(|r| r.tx.clone());
            match tx {
                // Backpressure: a slow local client slows the whole session, but
                // never loses data.
                Some(tx) => {
                    let _ = tx.send(data).await;
                }
                None if shared.debug => eprintln!("[p2p] datos para realm {realm:08x} desconocido"),
                None => {}
            }
        }
        _ => {}
    }
}

/// Sends again what the device did not acknowledge; gives up after `max` tries of a packet.
async fn retransmit(shared: Arc<Shared>, rto: Duration, max: u32) {
    let mut tick = tokio::time::interval((rto / 4).max(Duration::from_millis(20)));
    loop {
        tick.tick().await;
        if !shared.is_up() {
            return;
        }
        let (again, tries) = {
            let mut s = shared.session.lock().await;
            let again = s.due(Instant::now(), rto);
            (again, s.max_tries())
        };
        if tries > max {
            return shared.down(format!("el equipo no confirmó paquetes tras {max} reintentos (conexión con pérdidas)"));
        }
        if shared.debug && !again.is_empty() {
            let offs: Vec<String> =
                again.iter().filter_map(|b| Packet::parse(b).ok()).map(|p| p.sent.to_string()).collect();
            eprintln!("[p2p] retransmito {} paquete(s) sin confirmar (sent {})", again.len(), offs.join(","));
        }
        for bytes in again {
            if let Err(e) = shared.sock.send_to(&bytes, shared.peer).await {
                return shared.down(format!("error de red en el túnel: {e}"));
            }
        }
    }
}

async fn heartbeat(shared: Arc<Shared>, every: Duration) {
    let mut tick = tokio::time::interval(every);
    tick.tick().await;
    let mut last_report = Instant::now();
    loop {
        tick.tick().await;
        if !shared.is_up() {
            return;
        }
        if shared.debug && last_report.elapsed() >= Duration::from_secs(60) {
            last_report = Instant::now();
            let s = shared.session.lock().await;
            eprintln!(
                "[p2p] estadísticas: {} fuera de orden, {} duplicados recibidos, {} retransmitidos, {} sin confirmar",
                s.out_of_order,
                s.duplicates,
                s.retransmits,
                s.unacked()
            );
        }
        if let Err(e) = shared.send(Body::Heartbeat).await {
            return shared.down(format!("error de red en el túnel: {e}"));
        }
    }
}

async fn accept_loop(shared: Arc<Shared>, listener: TcpListener, remote_port: u32) {
    loop {
        let Ok((stream, from)) = listener.accept().await else {
            // Transient (e.g. too many open files): don't spin.
            tokio::time::sleep(Duration::from_millis(200)).await;
            continue;
        };
        if !shared.is_up() {
            drop(stream);
            continue;
        }
        if shared.debug {
            eprintln!("[p2p] conexión de {from} → puerto {remote_port} del equipo");
        }
        let task = tokio::spawn(serve(shared.clone(), stream, remote_port));
        let mut clients = lock(&shared.clients);
        clients.retain(|c| !c.is_finished());
        clients.push(task.abort_handle());
    }
}

/// One local connection = one realm.
async fn serve(shared: Arc<Shared>, stream: TcpStream, remote_port: u32) {
    let (tx, mut rx) = mpsc::channel::<Vec<u8>>(1024);
    let (conn_tx, conn_rx) = oneshot::channel();
    let realm = shared.new_realm(Realm { tx, connected: Some(conn_tx) });

    if shared.send(Body::Bind { realm, port: remote_port }).await.is_err() {
        lock(&shared.realms).remove(&realm);
        return;
    }
    match tokio::time::timeout(shared.bind_timeout, conn_rx).await {
        Ok(Ok(())) => {}
        outcome => {
            if shared.debug {
                let why = if outcome.is_err() { "no contestó" } else { "rechazó la conexión" };
                eprintln!("[p2p] el equipo {why} al puerto {remote_port} (realm {realm:08x})");
            }
            if lock(&shared.realms).remove(&realm).is_some() {
                let _ = shared.send(Body::Status { realm, status: "DISC".into() }).await;
            }
            return;
        }
    }

    let (mut rd, mut wr) = stream.into_split();
    let to_client = async {
        while let Some(data) = rx.recv().await {
            if wr.write_all(&data).await.is_err() {
                break;
            }
        }
    };
    // Ends with `true` on EOF (the client may only have half-closed), `false` when the
    // client is surely gone (reset) or the tunnel failed.
    let to_device = async {
        let mut buf = vec![0u8; 4096];
        loop {
            match rd.read(&mut buf).await {
                Ok(0) => return true,
                Err(_) => return false,
                Ok(n) => {
                    let body = Body::Payload { realm, data: buf[..n].to_vec() };
                    if shared.send(body).await.is_err() {
                        return false;
                    }
                }
            }
        }
    };
    let mut to_client = std::pin::pin!(to_client);
    tokio::select! {
        _ = &mut to_client => {}
        eof = to_device => {
            // EOF: the local client stopped sending (it may only have half-closed, like
            // `nc` does): PTCP has no half-close, so let the device's reply drain for a
            // while before closing the realm. A reset means it is gone: close right away,
            // so connections do not pile up on the device.
            if eof {
                let _ = tokio::time::timeout(shared.drain_after_eof, &mut to_client).await;
            }
        }
    }
    // If the realm is still registered, the close came from our side: tell the device.
    if lock(&shared.realms).remove(&realm).is_some() && shared.is_up() {
        let _ = shared.send(Body::Status { realm, status: "DISC".into() }).await;
    }
}
