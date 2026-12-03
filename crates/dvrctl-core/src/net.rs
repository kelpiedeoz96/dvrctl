//! Subnet handling, local subnet detection, ARP table and concurrent TCP port scan.

use std::collections::HashMap;
use std::fmt;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::str::FromStr;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use tokio::net::TcpStream;
use tokio::sync::Semaphore;
use tokio::task::JoinSet;

/// Largest scan we allow, to avoid accidentally sweeping a /8.
pub const MAX_HOSTS: u32 = 4096;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Cidr {
    pub network: Ipv4Addr,
    pub prefix: u8,
}

impl Cidr {
    pub fn new(addr: Ipv4Addr, prefix: u8) -> Result<Self> {
        if prefix > 32 {
            bail!("prefijo /{prefix} inválido (debe ser 0-32)");
        }
        let network = Ipv4Addr::from(u32::from(addr) & mask_bits(prefix));
        Ok(Cidr { network, prefix })
    }

    pub fn mask(&self) -> Ipv4Addr {
        Ipv4Addr::from(mask_bits(self.prefix))
    }

    pub fn contains(&self, ip: Ipv4Addr) -> bool {
        u32::from(ip) & mask_bits(self.prefix) == u32::from(self.network)
    }

    pub fn host_count(&self) -> u32 {
        match self.prefix {
            32 => 1,
            31 => 2,
            p => (1u32 << (32 - p)) - 2,
        }
    }

    /// Usable host addresses (excludes network and broadcast for /30 and larger).
    pub fn hosts(&self) -> impl Iterator<Item = Ipv4Addr> {
        let start = u32::from(self.network) as u64;
        let size = 1u64 << (32 - self.prefix as u32);
        let (first, last) = if self.prefix >= 31 {
            (start, start + size - 1)
        } else {
            (start + 1, start + size - 2)
        };
        (first..=last).map(|n| Ipv4Addr::from(n as u32))
    }
}

impl FromStr for Cidr {
    type Err = anyhow::Error;
    fn from_str(s: &str) -> Result<Self> {
        let (addr, prefix) = s.split_once('/').unwrap_or((s, "24"));
        let addr: Ipv4Addr = addr
            .trim()
            .parse()
            .with_context(|| format!("«{s}» no es una red válida; usa algo como 192.168.1.0/24"))?;
        let prefix: u8 = prefix
            .trim()
            .parse()
            .with_context(|| format!("prefijo inválido en «{s}»"))?;
        Cidr::new(addr, prefix)
    }
}

impl fmt::Display for Cidr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}/{}", self.network, self.prefix)
    }
}

fn mask_bits(prefix: u8) -> u32 {
    if prefix == 0 { 0 } else { u32::MAX << (32 - prefix as u32) }
}

/// Converts a dotted mask to a prefix length; errors on non-contiguous masks.
pub fn mask_to_prefix(mask: Ipv4Addr) -> Result<u8> {
    let bits = u32::from(mask);
    let prefix = bits.leading_ones();
    if bits.checked_shl(prefix).unwrap_or(0) != 0 {
        bail!("{mask} no es una máscara de red válida");
    }
    Ok(prefix as u8)
}

/// Default-route interface from /proc/net/route.
fn default_interface(route_table: &str) -> Option<String> {
    route_table
        .lines()
        .skip(1)
        .map(|l| l.split_whitespace().collect::<Vec<_>>())
        .filter(|f| f.len() > 7 && f[1] == "00000000" && f[7] == "00000000")
        .map(|f| f[0].to_string())
        .next()
}

/// Parses `ip -o -4 addr show` output into the first `inet a.b.c.d/n`.
fn parse_ip_addr(output: &str) -> Option<(Ipv4Addr, u8)> {
    output.lines().find_map(|line| {
        let mut words = line.split_whitespace();
        words.find(|w| *w == "inet")?;
        let (ip, prefix) = words.next()?.split_once('/')?;
        Some((ip.parse().ok()?, prefix.parse().ok()?))
    })
}

/// Detects the subnet of the interface holding the default route.
pub fn detect_local_subnet() -> Result<(Cidr, String)> {
    let hint = "pásala a mano, por ejemplo: dvrctl scan 192.168.1.0/24";
    let routes = std::fs::read_to_string("/proc/net/route")
        .with_context(|| format!("no pude leer /proc/net/route; {hint}"))?;
    let iface = default_interface(&routes)
        .with_context(|| format!("no encontré una ruta por defecto para detectar tu red; {hint}"))?;
    let out = std::process::Command::new("ip")
        .args(["-o", "-4", "addr", "show", "dev", &iface])
        .output()
        .with_context(|| format!("no pude ejecutar `ip` (iproute2); {hint}"))?;
    let text = String::from_utf8_lossy(&out.stdout);
    let (ip, prefix) = parse_ip_addr(&text)
        .with_context(|| format!("la interfaz {iface} no tiene IPv4; {hint}"))?;
    Ok((Cidr::new(ip, prefix)?, iface))
}

/// IP → MAC from /proc/net/arp (complete entries only).
pub fn read_arp() -> HashMap<Ipv4Addr, String> {
    std::fs::read_to_string("/proc/net/arp")
        .map(|t| parse_arp(&t))
        .unwrap_or_default()
}

pub fn parse_arp(text: &str) -> HashMap<Ipv4Addr, String> {
    text.lines()
        .skip(1)
        .filter_map(|line| {
            let f: Vec<&str> = line.split_whitespace().collect();
            if f.len() < 4 || f[2] == "0x0" || f[3] == "00:00:00:00:00:00" {
                return None;
            }
            Some((f[0].parse().ok()?, f[3].to_ascii_lowercase()))
        })
        .collect()
}

/// Known Dahua MAC prefixes (OUI). Heuristic only: Dahua also builds OEM gear.
const DAHUA_OUIS: &[&str] = &[
    "08:ed:ed", "14:a7:8b", "24:52:6a", "38:af:29", "3c:e3:6b", "3c:ef:8c", "4c:11:bf",
    "6c:1c:71", "90:02:a9", "9c:14:63", "a0:bd:1d", "b4:4c:3b", "bc:32:5f", "c0:39:5a",
    "d4:43:0e", "e0:50:8b", "f4:b1:c2",
];

pub fn is_dahua_mac(mac: &str) -> bool {
    let mac = mac.to_ascii_lowercase();
    DAHUA_OUIS.iter().any(|oui| mac.starts_with(oui))
}

/// Whether ufw is enabled (reads its config; no root needed).
pub fn ufw_enabled() -> bool {
    std::fs::read_to_string("/etc/ufw/ufw.conf")
        .is_ok_and(|t| t.lines().any(|l| l.trim().eq_ignore_ascii_case("ENABLED=yes")))
}

pub async fn port_open(ip: IpAddr, port: u16, timeout: Duration) -> bool {
    matches!(
        tokio::time::timeout(timeout, TcpStream::connect(SocketAddr::new(ip, port))).await,
        Ok(Ok(_))
    )
}

#[derive(Debug, Clone)]
pub struct HostResult {
    pub ip: Ipv4Addr,
    pub open_ports: Vec<u16>,
}

/// Probes `ports` on every host, at most `concurrency` connections in flight.
/// Returns only hosts with at least one open port, sorted by IP.
pub async fn scan(
    hosts: Vec<Ipv4Addr>,
    ports: &[u16],
    timeout: Duration,
    concurrency: usize,
) -> Vec<HostResult> {
    let sem = Arc::new(Semaphore::new(concurrency.max(1)));
    let mut set = JoinSet::new();
    for ip in hosts {
        for &port in ports {
            let sem = sem.clone();
            set.spawn(async move {
                let _permit = sem.acquire_owned().await.ok()?;
                port_open(IpAddr::V4(ip), port, timeout).await.then_some((ip, port))
            });
        }
    }
    let mut found: HashMap<Ipv4Addr, Vec<u16>> = HashMap::new();
    while let Some(res) = set.join_next().await {
        if let Ok(Some((ip, port))) = res {
            found.entry(ip).or_default().push(port);
        }
    }
    let mut out: Vec<HostResult> = found
        .into_iter()
        .map(|(ip, mut open_ports)| {
            open_ports.sort_unstable();
            HostResult { ip, open_ports }
        })
        .collect();
    out.sort_by_key(|h| h.ip);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cidr_parsing_and_hosts() {
        let c: Cidr = "192.168.1.77/24".parse().unwrap();
        assert_eq!(c.to_string(), "192.168.1.0/24");
        assert_eq!(c.host_count(), 254);
        let hosts: Vec<_> = c.hosts().collect();
        assert_eq!(hosts.len(), 254);
        assert_eq!(hosts[0], Ipv4Addr::new(192, 168, 1, 1));
        assert_eq!(hosts[253], Ipv4Addr::new(192, 168, 1, 254));
        assert!(c.contains(Ipv4Addr::new(192, 168, 1, 108)));
        assert!(!c.contains(Ipv4Addr::new(192, 168, 2, 1)));
        assert_eq!("10.0.0.5/32".parse::<Cidr>().unwrap().hosts().count(), 1);
        assert!("192.168.1.0/33".parse::<Cidr>().is_err());
        assert!("hola".parse::<Cidr>().is_err());
    }

    #[test]
    fn masks() {
        assert_eq!(mask_to_prefix(Ipv4Addr::new(255, 255, 255, 0)).unwrap(), 24);
        assert_eq!(mask_to_prefix(Ipv4Addr::new(255, 255, 254, 0)).unwrap(), 23);
        assert!(mask_to_prefix(Ipv4Addr::new(255, 0, 255, 0)).is_err());
    }

    #[test]
    fn parses_proc_files() {
        let route = "Iface\tDestination\tGateway \tFlags\tRefCnt\tUse\tMetric\tMask\n\
                     enp3s0\t0001A8C0\t00000000\t0001\t0\t0\t100\t00FFFFFF\n\
                     enp3s0\t00000000\t0101A8C0\t0003\t0\t0\t100\t00000000\n";
        assert_eq!(default_interface(route).as_deref(), Some("enp3s0"));

        let ip = "2: enp3s0    inet 192.168.1.10/24 brd 192.168.1.255 scope global dynamic enp3s0\\       valid_lft 1d";
        assert_eq!(parse_ip_addr(ip), Some((Ipv4Addr::new(192, 168, 1, 10), 24)));

        let arp = "IP address       HW type     Flags       HW address            Mask     Device\n\
                   192.168.1.108    0x1         0x2         3C:EF:8C:11:22:33     *        enp3s0\n\
                   192.168.1.99     0x1         0x0         00:00:00:00:00:00     *        enp3s0\n";
        let m = parse_arp(arp);
        assert_eq!(m.len(), 1);
        let mac = &m[&Ipv4Addr::new(192, 168, 1, 108)];
        assert!(is_dahua_mac(mac));
    }

    #[tokio::test]
    async fn scan_finds_local_listener() {
        // Loopback only: never touches the LAN.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let res = scan(vec![Ipv4Addr::LOCALHOST], &[port], Duration::from_millis(500), 8).await;
        assert_eq!(res.len(), 1);
        assert_eq!(res[0].open_ports, vec![port]);
    }
}
