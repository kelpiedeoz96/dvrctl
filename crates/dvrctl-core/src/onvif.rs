//! ONVIF WS-Discovery: a UDP multicast Probe to 239.255.255.250:3702, then collect the
//! unicast ProbeMatch replies for a while. XML is handled with a few string helpers
//! (namespace prefixes vary between vendors) to avoid an XML dependency.

use std::collections::BTreeMap;
use std::net::{IpAddr, Ipv4Addr, SocketAddr, SocketAddrV4};
use std::time::Duration;

use anyhow::{Context, Result};
use tokio::net::UdpSocket;
use tokio::time::Instant;

pub const MULTICAST: SocketAddrV4 = SocketAddrV4::new(Ipv4Addr::new(239, 255, 255, 250), 3702);

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OnvifDevice {
    pub xaddrs: Vec<String>,
    pub name: Option<String>,
    pub hardware: Option<String>,
}

impl OnvifDevice {
    /// Whether the scopes say it is a Dahua device.
    pub fn looks_dahua(&self) -> bool {
        let name = self.name.as_deref().unwrap_or("").to_ascii_lowercase();
        let hw = self.hardware.as_deref().unwrap_or("");
        name.contains("dahua") || hw.to_ascii_lowercase().contains("dahua") || hw.starts_with("DH-")
    }
}

/// One Probe message. `types` is e.g. `dn:NetworkVideoTransmitter`.
pub fn probe_message(message_id: &str, types: &str) -> String {
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<e:Envelope xmlns:e="http://www.w3.org/2003/05/soap-envelope" xmlns:w="http://schemas.xmlsoap.org/ws/2004/08/addressing" xmlns:d="http://schemas.xmlsoap.org/ws/2005/04/discovery" xmlns:dn="http://www.onvif.org/ver10/network/wsdl" xmlns:tds="http://www.onvif.org/ver10/device/wsdl"><e:Header><w:MessageID>{message_id}</w:MessageID><w:To e:mustUnderstand="true">urn:schemas-xmlsoap-org:ws:2005:04:discovery</w:To><w:Action e:mustUnderstand="true">http://schemas.xmlsoap.org/ws/2005/04/discovery/Probe</w:Action></e:Header><e:Body><d:Probe><d:Types>{types}</d:Types></d:Probe></e:Body></e:Envelope>"#
    )
}

/// Text content of every element whose local name (without namespace prefix) is `local`.
pub fn elements(xml: &str, local: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut rest = xml;
    while let Some(lt) = rest.find('<') {
        rest = &rest[lt + 1..];
        let end_name = rest.find(|c: char| c.is_whitespace() || c == '>' || c == '/').unwrap_or(rest.len());
        let full = &rest[..end_name];
        if full.starts_with(['/', '?', '!']) || full.rsplit(':').next() != Some(local) {
            continue;
        }
        let Some(gt) = rest.find('>') else { break };
        if rest[..gt].ends_with('/') {
            out.push(String::new()); // <X/>
            rest = &rest[gt + 1..];
            continue;
        }
        let body = &rest[gt + 1..];
        let close = format!("</{full}>");
        let Some(end) = body.find(&close) else { break };
        out.push(xml_unescape(body[..end].trim()));
        rest = &body[end + close.len()..];
    }
    out
}

fn xml_unescape(s: &str) -> String {
    s.replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
        .replace("&amp;", "&")
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && let Some(b) = s.get(i + 1..i + 3).and_then(|h| u8::from_str_radix(h, 16).ok())
        {
            out.push(b);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Parses a ProbeMatches reply. `None` if it is not one, or answers a different probe.
pub fn parse_probe_match(xml: &str, message_ids: &[String]) -> Option<OnvifDevice> {
    if elements(xml, "ProbeMatch").is_empty() {
        return None;
    }
    // Ignore replies to someone else's probe (RelatesTo is optional on some devices).
    if let Some(relates) = elements(xml, "RelatesTo").first()
        && !message_ids.iter().any(|id| id == relates)
    {
        return None;
    }
    let xaddrs = elements(xml, "XAddrs")
        .iter()
        .flat_map(|s| s.split_whitespace().map(str::to_string).collect::<Vec<_>>())
        .collect();
    let scopes: Vec<String> = elements(xml, "Scopes")
        .iter()
        .flat_map(|s| s.split_whitespace().map(str::to_string).collect::<Vec<_>>())
        .collect();
    let scope = |kind: &str| {
        let prefix = format!("onvif://www.onvif.org/{kind}/");
        scopes
            .iter()
            .find_map(|s| s.strip_prefix(&prefix))
            .map(percent_decode)
            .filter(|v| !v.is_empty())
    };
    Some(OnvifDevice { xaddrs, name: scope("name"), hardware: scope("hardware") })
}

fn uuid_v4() -> String {
    let mut b = crate::random_bytes::<16>();
    b[6] = (b[6] & 0x0f) | 0x40;
    b[8] = (b[8] & 0x3f) | 0x80;
    let h: String = b.iter().map(|x| format!("{x:02x}")).collect();
    format!("uuid:{}-{}-{}-{}-{}", &h[0..8], &h[8..12], &h[12..16], &h[16..20], &h[20..32])
}

/// Sends Probes to `target` and collects replies for `wait`, keyed by the sender's IP
/// (so a device answering several probes appears once).
///
/// `target` is the multicast group in normal use; the tests point it at a fake responder
/// on 127.0.0.1 so they never probe the real LAN.
pub async fn discover(target: SocketAddr, wait: Duration) -> Result<BTreeMap<Ipv4Addr, OnvifDevice>> {
    let socket = UdpSocket::bind("0.0.0.0:0")
        .await
        .context("no se pudo abrir un socket UDP")?;
    if target.ip().is_multicast() {
        socket
            .set_multicast_ttl_v4(1)
            .context("no se pudo configurar el TTL multicast")?;
    }

    // Dahua NVRs/XVRs sometimes only answer one of these types.
    let mut ids = Vec::new();
    for types in ["dn:NetworkVideoTransmitter", "tds:Device"] {
        let id = uuid_v4();
        socket
            .send_to(probe_message(&id, types).as_bytes(), target)
            .await
            .with_context(|| format!("no se pudo enviar el Probe a {target} (¿la red permite multicast?)"))?;
        ids.push(id);
    }

    let mut found = BTreeMap::new();
    let deadline = Instant::now() + wait;
    let mut buf = vec![0u8; 65535];
    loop {
        let recv = tokio::time::timeout_at(deadline, socket.recv_from(&mut buf)).await;
        let (n, from) = match recv {
            Err(_) => break, // time is up
            Ok(Err(_)) => {
                // A transient receive error must not abort the scan: keep listening.
                tokio::time::sleep(Duration::from_millis(20)).await;
                continue;
            }
            Ok(Ok(r)) => r,
        };
        let IpAddr::V4(ip) = from.ip() else { continue };
        let text = String::from_utf8_lossy(&buf[..n]);
        if let Some(dev) = parse_probe_match(&text, &ids) {
            let entry: &mut OnvifDevice = found.entry(ip).or_default();
            for x in dev.xaddrs {
                if !entry.xaddrs.contains(&x) {
                    entry.xaddrs.push(x);
                }
            }
            entry.name = entry.name.take().or(dev.name);
            entry.hardware = entry.hardware.take().or(dev.hardware);
        }
    }
    Ok(found)
}

/// A host found by the port scan, by ONVIF, or by both.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Found {
    pub ip: Ipv4Addr,
    pub open_ports: Vec<u16>,
    pub onvif: Option<OnvifDevice>,
}

/// Merges both discovery methods into one row per IP, keeping only hosts inside `cidr`.
/// Returns the rows sorted by IP and how many ONVIF replies were outside `cidr`.
pub fn merge(
    ports: Vec<crate::net::HostResult>,
    onvif: BTreeMap<Ipv4Addr, OnvifDevice>,
    cidr: &crate::net::Cidr,
) -> (Vec<Found>, usize) {
    let mut rows: BTreeMap<Ipv4Addr, Found> = ports
        .into_iter()
        .map(|h| (h.ip, Found { ip: h.ip, open_ports: h.open_ports, onvif: None }))
        .collect();
    let mut outside = 0;
    for (ip, dev) in onvif {
        if !cidr.contains(ip) {
            outside += 1;
            continue;
        }
        rows.entry(ip)
            .or_insert_with(|| Found { ip, open_ports: Vec::new(), onvif: None })
            .onvif = Some(dev);
    }
    (rows.into_values().collect(), outside)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn merge_dedupes_by_ip() {
        use crate::net::{Cidr, HostResult};
        let cidr: Cidr = "192.168.1.0/24".parse().unwrap();
        let ip = |n| Ipv4Addr::new(192, 168, 1, n);
        let ports = vec![
            HostResult { ip: ip(108), open_ports: vec![554, 37777] },
            HostResult { ip: ip(109), open_ports: vec![554] },
        ];
        let mut onvif = BTreeMap::new();
        onvif.insert(ip(108), OnvifDevice { name: Some("Dahua".into()), ..Default::default() });
        onvif.insert(ip(50), OnvifDevice::default());
        onvif.insert(Ipv4Addr::new(10, 0, 0, 9), OnvifDevice::default());
        let (rows, outside) = merge(ports, onvif, &cidr);
        assert_eq!(outside, 1);
        assert_eq!(rows.iter().map(|r| r.ip).collect::<Vec<_>>(), vec![ip(50), ip(108), ip(109)]);
        assert!(rows[0].open_ports.is_empty() && rows[0].onvif.is_some());
        assert_eq!(rows[1].open_ports, vec![554, 37777]);
        assert!(rows[1].onvif.is_some());
        assert!(rows[2].onvif.is_none());
    }

    pub const DAHUA_REPLY: &str = r#"<?xml version="1.0" encoding="utf-8" standalone="yes" ?><s:Envelope xmlns:sc="http://www.w3.org/2003/05/soap-encoding" xmlns:s="http://www.w3.org/2003/05/soap-envelope" xmlns:dn="http://www.onvif.org/ver10/network/wsdl" xmlns:tds="http://www.onvif.org/ver10/device/wsdl" xmlns:d="http://schemas.xmlsoap.org/ws/2005/04/discovery" xmlns:a="http://schemas.xmlsoap.org/ws/2004/08/addressing"><s:Header><a:MessageID>uuid:aaaa</a:MessageID><a:To>http://schemas.xmlsoap.org/ws/2004/08/addressing/role/anonymous</a:To><a:Action>http://schemas.xmlsoap.org/ws/2005/04/discovery/ProbeMatches</a:Action><a:RelatesTo>uuid:mine</a:RelatesTo></s:Header><s:Body><d:ProbeMatches><d:ProbeMatch><a:EndpointReference><a:Address>uuid:bbbb</a:Address></a:EndpointReference><d:Types>dn:NetworkVideoTransmitter tds:Device</d:Types><d:Scopes>onvif://www.onvif.org/location/country/china onvif://www.onvif.org/name/Dahua onvif://www.onvif.org/hardware/DH-XVR5104HS-I3 onvif://www.onvif.org/Profile/Streaming</d:Scopes><d:XAddrs>http://192.168.1.108/onvif/device_service</d:XAddrs><d:MetadataVersion>1</d:MetadataVersion></d:ProbeMatch></d:ProbeMatches></s:Body></s:Envelope>"#;

    #[test]
    fn parses_dahua_probe_match() {
        let d = parse_probe_match(DAHUA_REPLY, &["uuid:mine".into()]).unwrap();
        assert_eq!(d.xaddrs, vec!["http://192.168.1.108/onvif/device_service"]);
        assert_eq!(d.name.as_deref(), Some("Dahua"));
        assert_eq!(d.hardware.as_deref(), Some("DH-XVR5104HS-I3"));
        assert!(d.looks_dahua());
    }

    #[test]
    fn ignores_replies_to_other_probes_and_garbage() {
        assert!(parse_probe_match(DAHUA_REPLY, &["uuid:other".into()]).is_none());
        assert!(parse_probe_match("not xml at all <<<", &[]).is_none());
        assert!(parse_probe_match("<a:Probe><d:Types>x</d:Types></a:Probe>", &[]).is_none());
    }

    #[test]
    fn scopes_are_percent_decoded() {
        let xml = "<ProbeMatch><Scopes>onvif://www.onvif.org/name/IP%20Camera</Scopes></ProbeMatch>";
        assert_eq!(parse_probe_match(xml, &[]).unwrap().name.as_deref(), Some("IP Camera"));
    }

    #[test]
    fn probe_is_well_formed() {
        let id = uuid_v4();
        assert!(id.starts_with("uuid:") && id.len() == 41, "{id}");
        let p = probe_message(&id, "dn:NetworkVideoTransmitter");
        assert_eq!(elements(&p, "MessageID"), vec![id]);
        assert_eq!(elements(&p, "Types"), vec!["dn:NetworkVideoTransmitter"]);
    }
}
