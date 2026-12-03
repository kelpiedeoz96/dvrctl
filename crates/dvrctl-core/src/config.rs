//! Saved devices in `~/.config/dvrctl/devices.toml`. Never contains passwords.

use std::fs;
use std::io::Write;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

pub const DEVICES_FILE: &str = "devices.toml";

/// How to reach a device.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Connect {
    /// Always `host` (LAN, or a public IP/domain with forwarded ports).
    Local,
    /// Always P2P by serial number.
    P2p,
    /// `host` if it answers quickly, else P2P.
    Auto,
}

impl Connect {
    pub fn label(self) -> &'static str {
        match self {
            Connect::Local => "local",
            Connect::P2p => "p2p",
            Connect::Auto => "auto",
        }
    }
}

impl std::str::FromStr for Connect {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, String> {
        match s.trim().to_ascii_lowercase().as_str() {
            "local" => Ok(Connect::Local),
            "p2p" => Ok(Connect::P2p),
            "auto" => Ok(Connect::Auto),
            other => Err(format!("conexión «{other}» desconocida: usa auto, local o p2p")),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Device {
    pub name: String,
    /// IP or domain. May be empty for a P2P-only device.
    #[serde(default)]
    pub host: String,
    pub user: String,
    pub channels: u32,
    #[serde(default = "default_http_port")]
    pub http_port: u16,
    #[serde(default = "default_rtsp_port")]
    pub rtsp_port: u16,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// Serial number, for P2P. Not a secret.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub serial: Option<String>,
    /// Unset: `local` without serial, `auto` with one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub connect: Option<Connect>,
}

impl Device {
    /// The effective connection mode. Without a host, only P2P is possible.
    pub fn connect_mode(&self) -> Connect {
        let mode = self.connect.unwrap_or(if self.serial.is_some() { Connect::Auto } else { Connect::Local });
        if self.host.is_empty() && self.serial.is_some() { Connect::P2p } else { mode }
    }

    /// Short "where" for listings: host, `SN …`, or both.
    pub fn place(&self) -> String {
        match (&self.host, &self.serial) {
            (h, None) => h.clone(),
            (h, Some(sn)) if h.is_empty() => format!("SN {sn}"),
            (h, Some(sn)) => format!("{h} / SN {sn}"),
        }
    }
}

impl Default for Device {
    fn default() -> Self {
        Device {
            name: String::new(),
            host: String::new(),
            user: "admin".into(),
            channels: 1,
            http_port: default_http_port(),
            rtsp_port: default_rtsp_port(),
            model: None,
            serial: None,
            connect: None,
        }
    }
}

fn default_http_port() -> u16 {
    80
}
fn default_rtsp_port() -> u16 {
    554
}

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct Config {
    #[serde(default, rename = "device")]
    pub devices: Vec<Device>,
}

/// `$DVRCTL_CONFIG_DIR`, else `$XDG_CONFIG_HOME/dvrctl`, else `~/.config/dvrctl`.
pub fn config_dir() -> Result<PathBuf> {
    if let Some(dir) = std::env::var_os("DVRCTL_CONFIG_DIR").filter(|v| !v.is_empty()) {
        return Ok(PathBuf::from(dir));
    }
    if let Some(xdg) = std::env::var_os("XDG_CONFIG_HOME").filter(|v| !v.is_empty()) {
        return Ok(PathBuf::from(xdg).join("dvrctl"));
    }
    let home = std::env::var_os("HOME").context("no está definida $HOME; no sé dónde guardar la configuración")?;
    Ok(PathBuf::from(home).join(".config").join("dvrctl"))
}

/// Creates the directory with 0700 if missing.
pub fn ensure_dir(dir: &Path) -> Result<()> {
    if !dir.exists() {
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(dir)
            .with_context(|| format!("no se pudo crear {}", dir.display()))?;
    }
    Ok(())
}

/// Writes `contents` atomically (temp file + rename) with the given permissions.
pub fn write_private(path: &Path, contents: &str, mode: u32) -> Result<()> {
    let dir = path.parent().context("ruta sin directorio")?;
    ensure_dir(dir)?;
    let tmp = path.with_extension("tmp");
    {
        let _ = fs::remove_file(&tmp);
        let mut f = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(mode)
            .open(&tmp)
            .with_context(|| format!("no se pudo escribir {}", tmp.display()))?;
        f.write_all(contents.as_bytes())?;
        f.sync_all()?;
    }
    fs::rename(&tmp, path).with_context(|| format!("no se pudo guardar {}", path.display()))?;
    Ok(())
}

impl Config {
    pub fn load(dir: &Path) -> Result<Self> {
        let path = dir.join(DEVICES_FILE);
        match fs::read_to_string(&path) {
            Ok(text) => toml::from_str(&text)
                .with_context(|| format!("{} tiene un formato inválido", path.display())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Config::default()),
            Err(e) => Err(e).with_context(|| format!("no se pudo leer {}", path.display())),
        }
    }

    pub fn save(&self, dir: &Path) -> Result<()> {
        let text = toml::to_string_pretty(self).context("no se pudo serializar la configuración")?;
        write_private(&dir.join(DEVICES_FILE), &text, 0o644)
    }

    /// Finds a device by name, or else by host, or else by serial number.
    pub fn find(&self, key: &str) -> Option<&Device> {
        if key.is_empty() {
            return None;
        }
        self.devices
            .iter()
            .find(|d| d.name == key)
            .or_else(|| self.devices.iter().find(|d| d.host == key))
            .or_else(|| self.devices.iter().find(|d| d.serial.as_deref().is_some_and(|s| s.eq_ignore_ascii_case(key))))
    }

    pub fn find_mut(&mut self, name: &str) -> Option<&mut Device> {
        self.devices.iter_mut().find(|d| d.name == name)
    }

    /// Inserts or replaces (matching by name). Returns true if it replaced one.
    pub fn upsert(&mut self, device: Device) -> bool {
        if let Some(existing) = self.find_mut(&device.name) {
            *existing = device;
            true
        } else {
            self.devices.push(device);
            false
        }
    }

    pub fn remove(&mut self, key: &str) -> Option<Device> {
        let name = self.find(key)?.name.clone();
        let pos = self.devices.iter().position(|d| d.name == name)?;
        Some(self.devices.remove(pos))
    }

    /// Resolves `[dispositivo]`: the named one, or all if none given.
    pub fn select(&self, key: Option<&str>) -> Result<Vec<&Device>> {
        match key {
            Some(k) => match self.find(k) {
                Some(d) => Ok(vec![d]),
                None => bail!("no hay ningún equipo guardado llamado, con IP o con SN «{k}». Mira `dvrctl list`"),
            },
            None if self.devices.is_empty() => {
                bail!("no hay equipos guardados. Añade uno con `dvrctl add <ip> --user admin`")
            }
            None => Ok(self.devices.iter().collect()),
        }
    }
}

/// Default device name from its host: `dvr-108` for 192.168.1.108.
pub fn default_name(host: &str) -> String {
    match host.parse::<std::net::Ipv4Addr>() {
        Ok(ip) => format!("dvr-{}", ip.octets()[3]),
        Err(_) => host.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_and_lookup() {
        let dir = crate::test_util::temp_dir("config");
        let mut cfg = Config::default();
        cfg.upsert(Device {
            name: "dvr-108".into(),
            host: "192.168.1.108".into(),
            user: "admin".into(),
            channels: 4,
            http_port: 80,
            rtsp_port: 554,
            model: Some("XVR".into()),
            serial: Some("ABC0123456789XY".into()),
            connect: None,
        });
        cfg.save(&dir).unwrap();
        let loaded = Config::load(&dir).unwrap();
        assert_eq!(loaded.devices, cfg.devices);
        assert_eq!(loaded.find("192.168.1.108").unwrap().name, "dvr-108");
        assert!(loaded.select(Some("nope")).is_err());
        assert_eq!(loaded.find("abc0123456789xy").unwrap().name, "dvr-108");
        assert!(loaded.find("").is_none());
        assert_eq!(default_name("192.168.1.109"), "dvr-109");
    }

    #[test]
    fn old_files_still_load_and_connect_defaults() {
        let dir = crate::test_util::temp_dir("config-old");
        std::fs::write(
            dir.join(DEVICES_FILE),
            "[[device]]\nname = \"a\"\nhost = \"10.0.0.1\"\nuser = \"admin\"\nchannels = 4\n\n\
             [[device]]\nname = \"b\"\nuser = \"admin\"\nchannels = 8\nserial = \"SN123456\"\nconnect = \"p2p\"\n",
        )
        .unwrap();
        let cfg = Config::load(&dir).unwrap();
        let (a, b) = (&cfg.devices[0], &cfg.devices[1]);
        assert_eq!((a.serial.as_deref(), a.connect, a.connect_mode()), (None, None, Connect::Local));
        assert_eq!((b.host.as_str(), b.connect_mode()), ("", Connect::P2p));
        assert_eq!(b.place(), "SN SN123456");
        let auto = Device { host: "h".into(), serial: Some("SN1".into()), ..Device::default() };
        assert_eq!(auto.connect_mode(), Connect::Auto);
        // Without a host, "auto" can only mean P2P.
        let no_host = Device { connect: Some(Connect::Auto), ..Device { serial: Some("SN1".into()), ..Device::default() } };
        assert_eq!(no_host.connect_mode(), Connect::P2p);
        // An unset `connect` is not written, so old readers are not confused.
        cfg.save(&dir).unwrap();
        let text = std::fs::read_to_string(dir.join(DEVICES_FILE)).unwrap();
        assert_eq!(text.matches("connect").count(), 1, "{text}");
        assert_eq!("P2P".parse::<Connect>().unwrap(), Connect::P2p);
        assert!("lan".parse::<Connect>().is_err());
    }
}
