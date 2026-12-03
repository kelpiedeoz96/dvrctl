//! Where to actually connect to a saved device: its host as is, or a P2P tunnel by serial
//! number. Everything that talks to a device (CGI client, RTSP URLs) should go through
//! [`resolve`] instead of using `device.host` directly.
//!
//! In `auto`, a host that answers is only used after checking, **without credentials**, that
//! it reports the saved serial number: at another place the same private IP may belong to
//! someone else's device, which must never receive our password.

use std::time::Duration;

use anyhow::{Context, Result, bail};

use crate::config::{Connect, Device};
use crate::dahua::Client;
use crate::p2p::{self, Route, Tunnel, TunnelOpts};

/// How long `auto` waits for the host to accept a TCP connection before going P2P.
pub const AUTO_CHECK_TIMEOUT: Duration = Duration::from_millis(1500);
/// How long `auto` waits for the (unauthenticated) serial number answer.
pub const SERIAL_CHECK_TIMEOUT: Duration = Duration::from_secs(3);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Via {
    Local,
    P2p(Route),
}

impl Via {
    pub fn label(self) -> &'static str {
        match self {
            Via::Local => "local",
            Via::P2p(Route::Direct) => "P2P directo",
            Via::P2p(Route::Relay) => "P2P relay",
        }
    }
}

/// Why [`resolve`] chose local or P2P (shown in the CLI and the GUI).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Why {
    /// `connect = "local"` or `"p2p"` in devices.toml.
    Fixed,
    /// auto: the host answered and reported the saved serial number.
    SerialMatches,
    /// auto: the host answered; there is no saved serial to check it against.
    NoSerialToCheck,
    /// auto: no host saved.
    NoHost,
    /// auto: the host did not accept a connection.
    HostDown,
    /// auto: the host answered with another serial number (another device, another network).
    OtherSerial(String),
    /// auto: the host answered but did not tell its serial number without logging in.
    SerialUnknown(String),
}

impl Why {
    /// Short form for the GUI tree.
    pub fn short(&self) -> &'static str {
        match self {
            Why::Fixed => "fijo",
            Why::SerialMatches => "SN verificado",
            Why::NoSerialToCheck => "SN sin comprobar",
            Why::NoHost => "sin IP",
            Why::HostDown => "IP no responde",
            Why::OtherSerial(_) => "SN distinto",
            Why::SerialUnknown(_) => "SN no legible",
        }
    }

    /// Full explanation, for messages and tooltips. `place` is `host:port`.
    pub fn explain(&self, place: &str) -> String {
        match self {
            Why::Fixed => "conexión fijada en la configuración".into(),
            Why::SerialMatches => format!("{place} responde y su número de serie coincide"),
            Why::NoSerialToCheck => {
                format!("{place} responde (no hay número de serie guardado para comprobar que es el mismo equipo)")
            }
            Why::NoHost => "no hay IP guardada".into(),
            Why::HostDown => format!("IP no responde: {place}"),
            Why::OtherSerial(sn) => format!(
                "SN distinto: en {place} hay otro equipo (SN {sn}); probablemente estás en otra red. \
                 No se le envió la clave"
            ),
            Why::SerialUnknown(e) => {
                format!("no pude comprobar el número de serie de {place} sin clave ({e}); no se le envió la clave")
            }
        }
    }
}

/// A reachable address for a device. For P2P it owns the tunnel: keep the `Endpoint`
/// alive as long as its ports are in use (one tunnel per device, shared by its channels).
pub struct Endpoint {
    pub host: String,
    pub http_port: u16,
    pub rtsp_port: u16,
    pub via: Via,
    pub why: Why,
    pub tunnel: Option<Tunnel>,
}

impl Endpoint {
    /// `device` with host and ports replaced by this endpoint's (for `rtsp::url`, `Client`…).
    pub fn device(&self, device: &Device) -> Device {
        Device { host: self.host.clone(), http_port: self.http_port, rtsp_port: self.rtsp_port, ..device.clone() }
    }

    /// One line for the user: `local (… responde y su número de serie coincide)`.
    pub fn summary(&self, device: &Device) -> String {
        format!("{} ({})", self.via.label(), self.why.explain(&format!("{}:{}", device.host, device.http_port)))
    }

    fn local(device: &Device, why: Why) -> Endpoint {
        Endpoint {
            host: device.host.clone(),
            http_port: device.http_port,
            rtsp_port: device.rtsp_port,
            via: Via::Local,
            why,
            tunnel: None,
        }
    }
}

/// Resolves `device` according to its connection mode (see [`Device::connect_mode`]).
/// `opts.remote_*_port` are taken from the device.
pub async fn resolve(device: &Device, opts: &TunnelOpts) -> Result<Endpoint> {
    resolve_notify(device, opts, |_| {}).await
}

/// Like [`resolve`]; `before_p2p` is called with the reason right before opening the tunnel
/// (which takes several seconds), so the caller can tell the user.
pub async fn resolve_notify(device: &Device, opts: &TunnelOpts, before_p2p: impl FnOnce(&Why)) -> Result<Endpoint> {
    match device.connect_mode() {
        Connect::Local => {
            if device.host.is_empty() {
                bail!("{} no tiene IP ni número de serie guardados; vuelve a añadirlo", device.name);
            }
            Ok(Endpoint::local(device, Why::Fixed))
        }
        Connect::P2p => {
            let why = if device.host.is_empty() && device.connect != Some(Connect::P2p) { Why::NoHost } else { Why::Fixed };
            before_p2p(&why);
            open_p2p(device, opts, why).await
        }
        Connect::Auto => {
            let why = check_host(device).await;
            if matches!(why, Why::SerialMatches | Why::NoSerialToCheck) {
                return Ok(Endpoint::local(device, why));
            }
            let place = format!("{}:{}", device.host, device.http_port);
            let context = format!("{}; probé por P2P", why.explain(&place));
            before_p2p(&why);
            open_p2p(device, opts, why).await.context(context)
        }
    }
}

/// auto: is the saved host there, and is it the same device? Never sends credentials.
pub async fn check_host(device: &Device) -> Why {
    if device.host.is_empty() {
        return Why::NoHost;
    }
    if !host_answers(&device.host, device.http_port, AUTO_CHECK_TIMEOUT).await {
        return Why::HostDown;
    }
    let Some(saved) = device.serial.as_deref() else { return Why::NoSerialToCheck };
    match Client::serial_without_login(&device.host, device.http_port, SERIAL_CHECK_TIMEOUT).await {
        Ok(found) if found.eq_ignore_ascii_case(saved.trim()) => Why::SerialMatches,
        Ok(found) => Why::OtherSerial(found),
        Err(e) => Why::SerialUnknown(e),
    }
}

async fn open_p2p(device: &Device, opts: &TunnelOpts, why: Why) -> Result<Endpoint> {
    let Some(serial) = device.serial.as_deref() else {
        bail!(
            "{} está configurado para P2P pero no tiene número de serie; añádelo con \
             `dvrctl add-p2p <SN> --name {}`",
            device.name,
            device.name
        );
    };
    let opts = TunnelOpts {
        remote_http_port: device.http_port,
        remote_rtsp_port: device.rtsp_port,
        ..opts.clone()
    };
    let tunnel = p2p::open(serial, &opts)
        .await
        .with_context(|| format!("no pude abrir el túnel P2P con {} (SN {serial})", device.name))?;
    Ok(Endpoint {
        host: "127.0.0.1".into(),
        http_port: tunnel.http_port,
        rtsp_port: tunnel.rtsp_port,
        via: Via::P2p(tunnel.route),
        why,
        tunnel: Some(tunnel),
    })
}

/// Whether `host:port` accepts a TCP connection within `timeout`.
pub async fn host_answers(host: &str, port: u16, timeout: Duration) -> bool {
    if host.is_empty() {
        return false;
    }
    matches!(
        tokio::time::timeout(timeout, tokio::net::TcpStream::connect((host, port))).await,
        Ok(Ok(_))
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn local_needs_no_network_and_p2p_needs_a_serial() {
        let d = Device { name: "a".into(), host: "192.0.2.1".into(), ..Device::default() };
        let e = resolve(&d, &TunnelOpts::default()).await.unwrap();
        assert_eq!((e.host.as_str(), e.via, e.tunnel.is_none()), ("192.0.2.1", Via::Local, true));
        assert_eq!(e.why, Why::Fixed);
        let moved = e.device(&d);
        assert_eq!(moved.name, "a");

        let p2p_no_sn = Device { connect: Some(Connect::P2p), ..d.clone() };
        let err = resolve(&p2p_no_sn, &TunnelOpts::default()).await.err().unwrap();
        assert!(format!("{err:#}").contains("add-p2p"), "{err:#}");

        let nothing = Device { name: "b".into(), ..Device::default() };
        assert!(resolve(&nothing, &TunnelOpts::default()).await.is_err());
    }

    #[tokio::test]
    async fn host_check() {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        assert!(host_answers("127.0.0.1", port, AUTO_CHECK_TIMEOUT).await);
        drop(l);
        assert!(!host_answers("127.0.0.1", port, AUTO_CHECK_TIMEOUT).await);
        assert!(!host_answers("", 80, AUTO_CHECK_TIMEOUT).await);
    }
}
