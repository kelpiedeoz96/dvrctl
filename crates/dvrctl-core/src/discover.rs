//! Network discovery shared by the CLI (`dvrctl scan`) and the GUI ("Buscar en la red"):
//! TCP port scan (554, 37777) and ONVIF WS-Discovery run concurrently, merged by IP, with the
//! MAC from the ARP table and a "does it look Dahua?" verdict.

use std::net::{Ipv4Addr, SocketAddr};
use std::time::Duration;

use anyhow::{Result, bail};

use crate::net::{self, Cidr};
use crate::onvif::{self, OnvifDevice};

pub const PORTS: [u16; 2] = [554, 37777];

#[derive(Debug, Clone)]
pub struct ScanOptions {
    pub timeout: Duration,
    pub concurrency: usize,
    /// ONVIF target and how long to wait for replies; `None` disables ONVIF.
    pub onvif: Option<(SocketAddr, Duration)>,
}

impl Default for ScanOptions {
    fn default() -> Self {
        ScanOptions {
            timeout: Duration::from_millis(400),
            concurrency: 256,
            onvif: Some((SocketAddr::V4(onvif::MULTICAST), Duration::from_secs(2))),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    Yes,
    Probable,
    No,
}

impl Verdict {
    pub fn label(self) -> &'static str {
        match self {
            Verdict::Yes => "sí",
            Verdict::Probable => "probable",
            Verdict::No => "no",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Host {
    pub ip: Ipv4Addr,
    pub mac: Option<String>,
    pub open_ports: Vec<u16>,
    pub onvif: Option<OnvifDevice>,
}

impl Host {
    pub fn rtsp(&self) -> bool {
        self.open_ports.contains(&554)
    }

    /// Port 37777 is Dahua's private protocol.
    pub fn dahua_port(&self) -> bool {
        self.open_ports.contains(&37777)
    }

    pub fn verdict(&self) -> Verdict {
        if self.dahua_port() || self.onvif.as_ref().is_some_and(|o| o.looks_dahua()) {
            Verdict::Yes
        } else if self.mac.as_deref().is_some_and(net::is_dahua_mac) {
            Verdict::Probable
        } else {
            Verdict::No
        }
    }

    /// Model as reported by ONVIF, if any.
    pub fn model(&self) -> Option<&str> {
        self.onvif.as_ref().and_then(|o| o.hardware.as_deref())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OnvifOutcome {
    Disabled,
    /// Discovery could not run (no multicast route, ...); the port scan still did.
    Failed(String),
    Done { responders: usize },
}

#[derive(Debug, Clone)]
pub struct ScanReport {
    pub cidr: Cidr,
    pub hosts: Vec<Host>,
    /// ONVIF replies from outside `cidr` (not shown).
    pub outside: usize,
    pub onvif: OnvifOutcome,
}

impl ScanReport {
    /// Explanation when nothing answered ONVIF although Dahua-looking devices were found.
    pub fn onvif_hint(&self, ufw_enabled: bool) -> Option<String> {
        let silent = matches!(self.onvif, OnvifOutcome::Done { responders: 0 });
        let dahua_without_onvif = self.hosts.iter().any(|h| h.verdict() != Verdict::No && h.onvif.is_none());
        if !(silent && dahua_without_onvif) {
            return None;
        }
        Some(if ufw_enabled {
            format!(
                "ningún equipo respondió por ONVIF y tienes ufw activo: probablemente descarta las \
                 respuestas (llegan por unicast desde el puerto 3702). Para permitirlas desde tu red:\n  \
                 sudo ufw allow proto udp from {} port 3702\n\
                 Si no, puede que ONVIF esté desactivado en el equipo.",
                self.cidr
            )
        } else {
            "ningún equipo respondió por ONVIF. Puede que ONVIF esté desactivado en el equipo \
             o que un firewall bloquee las respuestas UDP (puerto 3702)."
                .to_string()
        })
    }
}

/// Scans `cidr`. Fails only for an oversized network; ONVIF problems end up in `report.onvif`.
pub async fn scan(cidr: Cidr, opts: &ScanOptions) -> Result<ScanReport> {
    let n = cidr.host_count();
    if n > net::MAX_HOSTS {
        bail!(
            "{cidr} tiene {n} direcciones; el máximo es {}. Usa una red más pequeña, p. ej. /24",
            net::MAX_HOSTS
        );
    }
    let port_scan = net::scan(cidr.hosts().collect(), &PORTS, opts.timeout, opts.concurrency);
    let discovery = async {
        match opts.onvif {
            Some((target, wait)) => Some(onvif::discover(target, wait).await),
            None => None,
        }
    };
    let (ports, discovered) = tokio::join!(port_scan, discovery);

    let (found, outcome) = match discovered {
        None => (Default::default(), OnvifOutcome::Disabled),
        Some(Err(e)) => (Default::default(), OnvifOutcome::Failed(format!("{e:#}"))),
        Some(Ok(found)) => {
            let responders = found.len();
            (found, OnvifOutcome::Done { responders })
        }
    };
    let (rows, outside) = onvif::merge(ports, found, &cidr);

    // After the probes, the ARP table has the MACs of everything that answered.
    let arp = net::read_arp();
    let hosts = rows
        .into_iter()
        .map(|r| Host { mac: arp.get(&r.ip).cloned(), ip: r.ip, open_ports: r.open_ports, onvif: r.onvif })
        .collect();
    Ok(ScanReport { cidr, hosts, outside, onvif: outcome })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn host(ports: &[u16], mac: Option<&str>, onvif: Option<OnvifDevice>) -> Host {
        Host {
            ip: Ipv4Addr::new(192, 168, 1, 108),
            mac: mac.map(str::to_string),
            open_ports: ports.to_vec(),
            onvif,
        }
    }

    #[test]
    fn verdicts() {
        assert_eq!(host(&[554, 37777], None, None).verdict(), Verdict::Yes);
        let dahua_onvif = OnvifDevice { hardware: Some("DH-IPC-HFW".into()), ..Default::default() };
        assert_eq!(host(&[], None, Some(dahua_onvif)).verdict(), Verdict::Yes);
        assert_eq!(host(&[554], Some("14:a7:8b:00:00:01"), None).verdict(), Verdict::Probable);
        assert_eq!(host(&[554], Some("00:11:22:33:44:55"), None).verdict(), Verdict::No);
    }

    #[test]
    fn onvif_hint_only_when_relevant() {
        let cidr: Cidr = "192.168.1.0/24".parse().unwrap();
        let report = |hosts, onvif| ScanReport { cidr, hosts, outside: 0, onvif };
        let silent = OnvifOutcome::Done { responders: 0 };
        let r = report(vec![host(&[37777], None, None)], silent.clone());
        assert!(r.onvif_hint(true).unwrap().contains("sudo ufw allow proto udp from 192.168.1.0/24 port 3702"));
        assert!(!r.onvif_hint(false).unwrap().contains("ufw allow"));
        // Not Dahua, or ONVIF answered, or ONVIF failed/disabled: no hint.
        assert!(report(vec![host(&[554], None, None)], silent).onvif_hint(true).is_none());
        assert!(report(vec![host(&[37777], None, None)], OnvifOutcome::Done { responders: 1 }).onvif_hint(true).is_none());
        assert!(report(vec![host(&[37777], None, None)], OnvifOutcome::Disabled).onvif_hint(true).is_none());
    }
}
