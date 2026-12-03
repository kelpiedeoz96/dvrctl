//! Dahua P2P: reach a device by its serial number through the easy4ip cloud, the way
//! SmartPSS/DMSS do, and tunnel its HTTP and RTSP ports to 127.0.0.1.
//!
//! The protocol code is a port of **dh-p2p** by khoanguyen-3fc
//! (<https://github.com/khoanguyen-3fc/dh-p2p>), MIT license:
//!
//! > Copyright (c) 2023 khoanguyen-3fc
//!
//! The full license text is in `p2p/LICENSE-dh-p2p`.
//!
//! Changes from the original: no panics/`unwrap()` on network data, a timeout on every
//! read, unconnected UDP sockets filtered by peer (no race when the peer changes), one
//! PTCP session carrying several remote ports, automatic direct→relay fallback, liveness
//! detection, and no traffic dumps unless `DVRCTL_P2P_DEBUG=1`.

mod handshake;
pub mod ptcp;
pub mod tunnel;
pub mod wire;

pub use tunnel::{Mode, Route, State, Stats, Tunnel, TunnelOpts, open};

use std::fmt;

/// Everything that can go wrong opening or running a P2P tunnel.
#[derive(Debug)]
pub enum P2pError {
    InvalidSerial(String),
    Resolve { host: String, err: String },
    Io { what: String, err: std::io::Error },
    /// No usable answer from `peer` to `step` in time.
    Timeout { step: String, peer: String, secs: f64 },
    /// The cloud does not know the serial, or the device is not connected to it.
    NotOnline { serial: String, detail: String },
    /// The device asks for P2P authentication when opening the channel (HTTP 403).
    AuthRequired,
    Server { step: String, code: u16, status: String },
    Protocol(String),
    /// Hole punching to the device failed (typically: same LAN without NAT loopback).
    PunchFailed(String),
    Listen { port: u16, err: std::io::Error },
}

impl fmt::Display for P2pError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            P2pError::InvalidSerial(s) => write!(
                f,
                "«{s}» no parece un número de serie Dahua (solo letras y números, 6 a 40 caracteres; \
                 está en la etiqueta del equipo o en su menú Sistema → Información)"
            ),
            P2pError::Resolve { host, err } => {
                write!(f, "no pude resolver {host} ({err}); ¿hay conexión a internet?")
            }
            P2pError::Io { what, err } => write!(f, "{what}: {err}"),
            P2pError::Timeout { step, peer, secs } => write!(
                f,
                "sin respuesta de {peer} a «{step}» en {secs:.0} s; revisa la conexión a internet \
                 y que ningún firewall bloquee el tráfico UDP saliente"
            ),
            P2pError::NotOnline { serial, detail } => write!(
                f,
                "el servidor P2P no tiene en línea el equipo {serial} ({detail}). Revisa el número \
                 de serie, que el equipo tenga P2P activado y que tenga salida a internet"
            ),
            P2pError::AuthRequired => write!(
                f,
                "el equipo pide autenticación P2P al abrir el canal; dvrctl todavía no la soporta"
            ),
            P2pError::Server { step, code, status } => {
                write!(f, "el servidor P2P respondió «{code} {status}» a {step}")
            }
            P2pError::Protocol(m) => write!(f, "respuesta P2P inesperada: {m}"),
            P2pError::PunchFailed(m) => write!(
                f,
                "no se pudo conectar directo con el equipo ({m}); prueba con el modo relay"
            ),
            P2pError::Listen { port, err } => {
                write!(f, "no pude escuchar en 127.0.0.1:{port}: {err} (¿puerto ocupado? usa otro o 0)")
            }
        }
    }
}

impl std::error::Error for P2pError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            P2pError::Io { err, .. } | P2pError::Listen { err, .. } => Some(err),
            _ => None,
        }
    }
}

/// Checks the shape of a serial number (it ends up inside request paths).
pub fn validate_serial(serial: &str) -> Result<&str, P2pError> {
    let s = serial.trim();
    if (6..=40).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_alphanumeric()) {
        Ok(s)
    } else {
        Err(P2pError::InvalidSerial(serial.to_string()))
    }
}

/// `DVRCTL_P2P_DEBUG=1` enables protocol logs on stderr (headers only, never payloads).
pub(crate) fn debug_enabled() -> bool {
    std::env::var("DVRCTL_P2P_DEBUG").is_ok_and(|v| v == "1")
}

pub(crate) fn random_u32() -> u32 {
    u32::from_be_bytes(crate::random_bytes::<4>())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn serial_validation() {
        assert_eq!(validate_serial(" ABC0123456789XY ").unwrap(), "ABC0123456789XY");
        for bad in ["", "abc", "4B00/../x", "4B00 A6D", "ñandú1234", &"A".repeat(41)] {
            let e = validate_serial(bad).unwrap_err();
            assert!(matches!(e, P2pError::InvalidSerial(_)), "{bad}");
        }
    }
}
