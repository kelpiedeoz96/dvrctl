//! "Probar conexión": checks credentials and reads model and channels. Works the same for
//! local and remote devices (IP or domain), over HTTP with digest auth.

use crate::dahua::{ApiResult, Client};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeviceInfo {
    pub model: String,
    pub channels: u32,
    /// Serial number for P2P; `None` if the firmware does not report it.
    pub serial: Option<String>,
}

/// One authenticated attempt for the credentials check (Dahua locks accounts after several
/// failures): if the password is wrong, channel detection is not even tried.
/// `channels` skips detection when given.
pub async fn probe(
    host: &str,
    http_port: u16,
    user: &str,
    password: &str,
    channels: Option<u32>,
) -> ApiResult<DeviceInfo> {
    let client = Client::new(host, http_port, user, password)?;
    let model = client.device_type().await?;
    let channels = match channels {
        Some(n) => n,
        None => client.channel_count().await?,
    };
    // Not fatal: P2P is optional. (Bad credentials were already ruled out above.)
    let serial = client.serial_number().await.ok();
    Ok(DeviceInfo { model, channels, serial })
}

/// Whether `host` looks like a LAN address (private/loopback/link-local IPv4, localhost,
/// `.local`/`.lan` names). Anything else is treated as remote (shown with a warning that
/// RTSP video is not encrypted).
pub fn is_local_host(host: &str) -> bool {
    let host = host.trim().trim_end_matches('.').to_ascii_lowercase();
    if let Ok(ip) = host.parse::<std::net::Ipv4Addr>() {
        return ip.is_private() || ip.is_loopback() || ip.is_link_local();
    }
    host == "localhost" || host.ends_with(".local") || host.ends_with(".lan") || !host.contains('.')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_vs_remote() {
        for h in ["192.168.1.108", "10.0.0.5", "172.16.3.4", "127.0.0.1", "localhost", "dvr.local", "nvr", "169.254.1.2"] {
            assert!(is_local_host(h), "{h} debería ser local");
        }
        for h in ["8.8.8.8", "midvr.ddns.net", "camaras.ejemplo.com", "172.32.0.1"] {
            assert!(!is_local_host(h), "{h} debería ser remoto");
        }
    }
}
