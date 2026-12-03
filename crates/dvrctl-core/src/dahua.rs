//! Client for the Dahua HTTP CGI API (digest auth).

use std::collections::BTreeMap;
use std::fmt;
use std::net::Ipv4Addr;
use std::time::Duration;

use reqwest::header::{AUTHORIZATION, WWW_AUTHENTICATE};
use reqwest::{StatusCode, Url};

use crate::digest;

/// API errors, kept distinct so callers can react (e.g. never retry on bad credentials:
/// Dahua locks the account after a few failed logins).
#[derive(Debug)]
pub enum ApiError {
    Connect { addr: String, detail: String },
    Timeout { addr: String },
    Auth { user: String, addr: String },
    Http { addr: String, path: String, status: StatusCode, body: String },
    /// RTSP connection problem (refused, reset, closed, timed out), with what happened.
    Rtsp { addr: String, detail: String },
    Protocol(String),
}

impl fmt::Display for ApiError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ApiError::Connect { addr, detail } => write!(
                f,
                "no se pudo conectar a {addr} ({detail}). ¿Está encendido, en la misma red y es correcto el puerto HTTP?"
            ),
            ApiError::Timeout { addr } => {
                write!(f, "{addr} no respondió a tiempo. ¿Está encendido y es correcta la IP?")
            }
            ApiError::Auth { user, addr } => write!(
                f,
                "usuario o clave incorrectos para {user}@{addr}. Cuidado: Dahua bloquea la cuenta \
                 durante un rato tras varios intentos fallidos"
            ),
            ApiError::Http { addr, path, status, body } => {
                write!(f, "{addr} respondió {status} a {path}")?;
                if !body.is_empty() {
                    write!(f, ": {}", body.lines().collect::<Vec<_>>().join(" "))?;
                }
                Ok(())
            }
            ApiError::Rtsp { addr, detail } => write!(
                f,
                "RTSP en {addr}: {detail}. ¿Es correcto el puerto RTSP? Si es un túnel P2P, puede que se haya caído"
            ),
            ApiError::Protocol(msg) => f.write_str(msg),
        }
    }
}

impl std::error::Error for ApiError {}

pub type ApiResult<T> = Result<T, ApiError>;

pub struct Client {
    http: reqwest::Client,
    base: String,
    addr: String,
    user: String,
    password: String,
}

impl Client {
    pub fn new(host: &str, port: u16, user: &str, password: &str) -> ApiResult<Self> {
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(8))
            .connect_timeout(Duration::from_secs(3))
            .build()
            .map_err(|e| ApiError::Protocol(format!("no se pudo crear el cliente HTTP: {e}")))?;
        let addr = if port == 80 { host.to_string() } else { format!("{host}:{port}") };
        Ok(Client {
            http,
            base: format!("http://{host}:{port}"),
            addr,
            user: user.to_string(),
            password: password.to_string(),
        })
    }

    /// The full URL for a path, for display (contains no credentials).
    pub fn url_for(&self, path_and_query: &str) -> String {
        format!("{}{}", self.base, path_and_query)
    }

    /// GET with digest auth. Makes at most one authenticated attempt.
    pub async fn get(&self, path_and_query: &str) -> ApiResult<String> {
        let url = Url::parse(&self.url_for(path_and_query))
            .map_err(|e| ApiError::Protocol(format!("URL inválida {path_and_query}: {e}")))?;
        let mut resp = self.http.get(url.clone()).send().await.map_err(|e| self.net_err(e))?;

        if resp.status() == StatusCode::UNAUTHORIZED {
            let challenge = resp
                .headers()
                .get_all(WWW_AUTHENTICATE)
                .iter()
                .filter_map(|v| v.to_str().ok())
                .find_map(digest::parse_challenge)
                .ok_or_else(|| {
                    ApiError::Protocol(format!(
                        "{} pidió autenticación pero no ofrece Digest; ¿es un equipo Dahua?",
                        self.addr
                    ))
                })?;
            let uri = match url.query() {
                Some(q) => format!("{}?{q}", url.path()),
                None => url.path().to_string(),
            };
            let auth = digest::authorization(
                &challenge,
                &self.user,
                &self.password,
                "GET",
                &uri,
                1,
                &digest::new_cnonce(),
            )
            .map_err(|e| ApiError::Protocol(format!("{}: {e}", self.addr)))?;
            resp = self
                .http
                .get(url)
                .header(AUTHORIZATION, auth)
                .send()
                .await
                .map_err(|e| self.net_err(e))?;
            if resp.status() == StatusCode::UNAUTHORIZED {
                return Err(ApiError::Auth { user: self.user.clone(), addr: self.addr.clone() });
            }
        }

        let status = resp.status();
        let body = resp.text().await.map_err(|e| self.net_err(e))?;
        if !status.is_success() {
            return Err(ApiError::Http {
                addr: self.addr.clone(),
                path: path_and_query.split('?').next().unwrap_or("").to_string(),
                status,
                body: body.trim().to_string(),
            });
        }
        Ok(body)
    }

    fn net_err(&self, e: reqwest::Error) -> ApiError {
        if e.is_timeout() {
            ApiError::Timeout { addr: self.addr.clone() }
        } else {
            // Walk the source chain for the useful part ("Connection refused", ...).
            let mut detail = e.to_string();
            let mut src = std::error::Error::source(&e);
            while let Some(s) = src {
                detail = s.to_string();
                src = s.source();
            }
            ApiError::Connect { addr: self.addr.clone(), detail }
        }
    }

    /// Device model, e.g. "DH-XVR5104HS-I3". Also serves as a credentials check.
    pub async fn device_type(&self) -> ApiResult<String> {
        let body = self.get("/cgi-bin/magicBox.cgi?action=getDeviceType").await?;
        let table = parse_table(&body);
        table
            .get("type")
            .cloned()
            .ok_or_else(|| ApiError::Protocol(format!("respuesta inesperada de getDeviceType: {}", body.trim())))
    }

    /// Serial number (`sn=…`), used for P2P. Older firmware may not have it.
    pub async fn serial_number(&self) -> ApiResult<String> {
        let body = self.get("/cgi-bin/magicBox.cgi?action=getSerialNo").await?;
        parse_table(&body)
            .get("sn")
            .filter(|v| !v.is_empty())
            .cloned()
            .ok_or_else(|| ApiError::Protocol(format!("respuesta inesperada de getSerialNo: {}", body.trim())))
    }

    /// Serial number read **without sending any credentials**: Dahua puts it in the digest
    /// realm of the 401 answer (`Login to <SN>`), and some firmwares answer `getSerialNo`
    /// without login. `auto` uses it to check that the device at a saved IP is really ours
    /// before sending it the password (the same IP on another network may be someone else's).
    pub async fn serial_without_login(host: &str, port: u16, timeout: Duration) -> Result<String, String> {
        let http = reqwest::Client::builder()
            .timeout(timeout)
            .build()
            .map_err(|e| format!("no se pudo crear el cliente HTTP: {e}"))?;
        let url = format!("http://{host}:{port}/cgi-bin/magicBox.cgi?action=getSerialNo");
        let resp = http.get(&url).send().await.map_err(|e| {
            if e.is_timeout() { "no respondió a tiempo".to_string() } else { format!("sin respuesta HTTP ({e})") }
        })?;
        let status = resp.status();
        if status == StatusCode::UNAUTHORIZED {
            let realm = resp
                .headers()
                .get_all(WWW_AUTHENTICATE)
                .iter()
                .filter_map(|v| v.to_str().ok())
                .find_map(digest::parse_challenge)
                .map(|c| c.realm)
                .ok_or("pide autenticación sin Digest (¿no es un Dahua?)")?;
            return realm
                .strip_prefix("Login to ")
                .map(str::trim)
                .filter(|sn| crate::p2p::validate_serial(sn).is_ok())
                .map(str::to_string)
                .ok_or_else(|| format!("su realm «{realm}» no trae número de serie"));
        }
        if status.is_success() {
            let body = resp.text().await.map_err(|e| format!("respuesta cortada ({e})"))?;
            return parse_table(&body)
                .get("sn")
                .filter(|v| !v.is_empty())
                .cloned()
                .ok_or_else(|| "getSerialNo sin «sn=»".to_string());
        }
        Err(format!("respondió {status}"))
    }

    /// Number of video channels. Tries getCollect first, then counts ChannelTitle entries.
    pub async fn channel_count(&self) -> ApiResult<u32> {
        let first = match self.get("/cgi-bin/devVideoInput.cgi?action=getCollect").await {
            Ok(body) => match parse_table(&body).get("result").and_then(|v| v.parse::<u32>().ok()) {
                Some(n) if n > 0 => return Ok(n),
                _ => format!("getCollect respondió algo inesperado: {}", body.trim()),
            },
            Err(e @ ApiError::Auth { .. }) => return Err(e),
            Err(e) => e.to_string(),
        };

        let body = self
            .get("/cgi-bin/configManager.cgi?action=getConfig&name=ChannelTitle")
            .await
            .map_err(|e| match e {
                ApiError::Auth { .. } => e,
                other => ApiError::Protocol(format!(
                    "no pude detectar los canales ({first}; ChannelTitle: {other}). Indícalos con --channels N"
                )),
            })?;
        let n = count_indexed(&parse_table(&body), "ChannelTitle");
        if n == 0 {
            return Err(ApiError::Protocol(format!(
                "no pude detectar los canales ({first}; ChannelTitle vacío). Indícalos con --channels N"
            )));
        }
        Ok(n)
    }

    /// Channel names as set on the device (`ChannelTitle[i].Name`), index 0 = channel 1.
    pub async fn channel_titles(&self) -> ApiResult<Vec<String>> {
        let body = self.get("/cgi-bin/configManager.cgi?action=getConfig&name=ChannelTitle").await?;
        let table = parse_table(&body);
        let n = count_indexed(&table, "ChannelTitle");
        Ok((0..n)
            .map(|i| table.get(&format!("ChannelTitle[{i}].Name")).cloned().unwrap_or_default())
            .collect())
    }

    pub async fn network_config(&self) -> ApiResult<NetworkConfig> {
        let body = self.get("/cgi-bin/configManager.cgi?action=getConfig&name=Network").await?;
        NetworkConfig::parse(&body).map_err(|e| ApiError::Protocol(format!("{}: {e}", self.addr)))
    }

    /// Path+query that sets a static IP (no credentials in it).
    pub fn set_static_ip_path(iface: &str, ip: Ipv4Addr, mask: Ipv4Addr, gateway: Ipv4Addr) -> String {
        format!(
            "/cgi-bin/configManager.cgi?action=setConfig\
             &Network.{iface}.DhcpEnable=false\
             &Network.{iface}.IPAddress={ip}\
             &Network.{iface}.SubnetMask={mask}\
             &Network.{iface}.DefaultGateway={gateway}"
        )
    }

    /// Applies a static IP. The device answers "OK" and applies the change a few seconds later.
    pub async fn set_static_ip(
        &self,
        iface: &str,
        ip: Ipv4Addr,
        mask: Ipv4Addr,
        gateway: Ipv4Addr,
    ) -> ApiResult<()> {
        let path = Self::set_static_ip_path(iface, ip, mask, gateway);
        let body = self.get(&path).await.map_err(|e| match e {
            ApiError::Connect { .. } | ApiError::Timeout { .. } => ApiError::Protocol(format!(
                "se envió el cambio pero no llegó respuesta ({e}). Puede que se haya aplicado igual: \
                 comprueba con `dvrctl scan`"
            )),
            other => other,
        })?;
        if body.trim() != "OK" {
            return Err(ApiError::Protocol(format!(
                "{} rechazó el cambio de IP: {}",
                self.addr,
                body.trim()
            )));
        }
        Ok(())
    }
}

/// Parses Dahua's `key=value` line format, stripping the `table.` prefix.
pub fn parse_table(body: &str) -> BTreeMap<String, String> {
    body.lines()
        .filter_map(|line| line.trim().split_once('='))
        .map(|(k, v)| (k.strip_prefix("table.").unwrap_or(k).to_string(), v.trim().to_string()))
        .collect()
}

/// Counts distinct `Name[i]` indices in a table.
fn count_indexed(table: &BTreeMap<String, String>, name: &str) -> u32 {
    let prefix = format!("{name}[");
    let mut indices: Vec<u32> = table
        .keys()
        .filter_map(|k| k.strip_prefix(&prefix))
        .filter_map(|rest| rest.split(']').next()?.parse().ok())
        .collect();
    indices.sort_unstable();
    indices.dedup();
    indices.len() as u32
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NetworkConfig {
    pub interface: String,
    pub ip: Ipv4Addr,
    pub mask: Ipv4Addr,
    pub gateway: Ipv4Addr,
    pub dhcp: bool,
    pub mac: Option<String>,
}

impl NetworkConfig {
    pub fn parse(body: &str) -> Result<Self, String> {
        let t = parse_table(body);
        let interface = t
            .get("Network.DefaultInterface")
            .cloned()
            .unwrap_or_else(|| "eth0".to_string());
        let field = |name: &str| t.get(&format!("Network.{interface}.{name}"));
        let ip_field = |name: &str| -> Result<Ipv4Addr, String> {
            let v = field(name).ok_or_else(|| format!("falta Network.{interface}.{name} en la configuración de red"))?;
            v.parse().map_err(|_| format!("Network.{interface}.{name}={v} no es una IPv4 válida"))
        };
        Ok(NetworkConfig {
            ip: ip_field("IPAddress")?,
            mask: ip_field("SubnetMask")?,
            gateway: ip_field("DefaultGateway")?,
            dhcp: field("DhcpEnable").is_some_and(|v| v.eq_ignore_ascii_case("true")),
            mac: field("PhysicalAddress").cloned(),
            interface,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_network_config() {
        let body = "table.Network.DefaultInterface=eth0\r\n\
                    table.Network.Hostname=XVR\r\n\
                    table.Network.eth0.DefaultGateway=192.168.1.1\r\n\
                    table.Network.eth0.DhcpEnable=true\r\n\
                    table.Network.eth0.IPAddress=192.168.1.108\r\n\
                    table.Network.eth0.PhysicalAddress=3c:ef:8c:00:11:22\r\n\
                    table.Network.eth0.SubnetMask=255.255.255.0\r\n";
        let n = NetworkConfig::parse(body).unwrap();
        assert_eq!(n.interface, "eth0");
        assert_eq!(n.ip, Ipv4Addr::new(192, 168, 1, 108));
        assert_eq!(n.mask, Ipv4Addr::new(255, 255, 255, 0));
        assert!(n.dhcp);
        assert_eq!(n.mac.as_deref(), Some("3c:ef:8c:00:11:22"));
    }

    #[test]
    fn counts_channel_titles() {
        let t = parse_table(
            "table.ChannelTitle[0].Name=A\ntable.ChannelTitle[1].Name=B\ntable.ChannelTitle[1].Other=x\n",
        );
        assert_eq!(count_indexed(&t, "ChannelTitle"), 2);
    }
}
