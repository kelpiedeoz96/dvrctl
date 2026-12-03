//! "Añadir/Editar dispositivo" form: validation and saving (no GTK, testable).

use std::path::Path;

use anyhow::{Context, Result, bail};
use dvrctl_core::config::{Config, Connect, Device};
use dvrctl_core::secrets::{Location, Secrets};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeviceForm {
    pub name: String,
    pub host: String,
    pub http_port: u16,
    pub rtsp_port: u16,
    pub user: String,
    /// Empty when editing = keep the stored password.
    pub password: String,
    /// 0 = detect.
    pub channels: u32,
    /// Serial number for P2P; empty = none (filled in by "Probar conexión" when found).
    pub serial: String,
    pub connect: Connect,
}

impl Default for DeviceForm {
    fn default() -> Self {
        DeviceForm {
            name: String::new(),
            host: String::new(),
            http_port: 80,
            rtsp_port: 554,
            user: "admin".into(),
            password: String::new(),
            channels: 0,
            serial: String::new(),
            connect: Connect::Auto,
        }
    }
}

impl DeviceForm {
    pub fn from_device(d: &Device) -> Self {
        DeviceForm {
            name: d.name.clone(),
            host: d.host.clone(),
            http_port: d.http_port,
            rtsp_port: d.rtsp_port,
            user: d.user.clone(),
            password: String::new(),
            channels: d.channels,
            serial: d.serial.clone().unwrap_or_default(),
            connect: d.connect_mode(),
        }
    }

    /// The device this form describes (for resolving and probing before saving).
    pub fn device(&self, channels: u32) -> Device {
        let f = self.normalized();
        let serial = (!f.serial.is_empty()).then(|| f.serial.clone());
        Device {
            connect: stored_connect(f.connect, serial.as_deref(), &f.host),
            name: f.name,
            host: f.host,
            user: f.user,
            channels,
            http_port: f.http_port,
            rtsp_port: f.rtsp_port,
            model: None,
            serial,
        }
    }

    /// Trims the text fields.
    pub fn normalized(&self) -> Self {
        DeviceForm {
            name: self.name.trim().to_string(),
            host: self.host.trim().to_string(),
            user: self.user.trim().to_string(),
            serial: self.serial.trim().to_ascii_uppercase(),
            ..self.clone()
        }
    }
}

/// What goes to devices.toml for the chosen connection: nothing when it is what the device
/// would do anyway (keeps the file short and lets the default follow the serial).
fn stored_connect(connect: Connect, serial: Option<&str>, host: &str) -> Option<Connect> {
    let implied = Device { host: host.to_string(), serial: serial.map(str::to_string), ..Device::default() }.connect_mode();
    match connect {
        c if c == implied => None,
        // Auto without a serial can only be local: same thing.
        Connect::Auto if serial.is_none() => None,
        c => Some(c),
    }
}

/// Checks the form. `editing` is the original name of the device being edited.
pub fn validate(form: &DeviceForm, existing: &[Device], editing: Option<&str>) -> Result<(), String> {
    let f = form.normalized();
    if f.name.is_empty() {
        return Err("Falta el nombre".into());
    }
    if !f.serial.is_empty() && dvrctl_core::p2p::validate_serial(&f.serial).is_err() {
        return Err("El número de serie solo lleva letras y números (6 a 40), como en la etiqueta del equipo".into());
    }
    match f.connect {
        Connect::P2p if f.serial.is_empty() => return Err("Para conectar por P2P falta el número de serie".into()),
        Connect::Local if f.host.is_empty() => return Err("Para conexión local falta el host (IP o dominio)".into()),
        _ if f.host.is_empty() && f.serial.is_empty() => {
            return Err("Falta el host (IP o dominio) o el número de serie (P2P)".into());
        }
        _ => {}
    }
    if !f.host.is_empty() {
        if f.host.contains("://") || f.host.contains('/') {
            return Err("Escribe solo la IP o el dominio, sin http:// ni rutas".into());
        }
        if f.host.contains(char::is_whitespace) {
            return Err("El host no puede tener espacios".into());
        }
        if f.host.contains(':') {
            return Err("Pon el puerto en su campo, no en el host".into());
        }
    }
    if f.http_port == 0 || f.rtsp_port == 0 {
        return Err("Los puertos deben estar entre 1 y 65535".into());
    }
    if f.user.is_empty() {
        return Err("Falta el usuario".into());
    }
    if f.password.is_empty() && editing.is_none() {
        return Err("Falta la clave".into());
    }
    let others = existing.iter().filter(|d| Some(d.name.as_str()) != editing);
    for d in others {
        if d.name == f.name {
            return Err(format!("Ya hay un equipo llamado «{}»", f.name));
        }
        if !f.host.is_empty() && d.host.eq_ignore_ascii_case(&f.host) && d.http_port == f.http_port {
            return Err(format!("{}:{} ya está guardado como «{}»", f.host, f.http_port, d.name));
        }
        if !f.serial.is_empty() && d.serial.as_deref().is_some_and(|sn| sn.eq_ignore_ascii_case(&f.serial)) {
            return Err(format!("El número de serie {} ya está guardado como «{}»", f.serial, d.name));
        }
    }
    Ok(())
}

/// Saves a validated device: password to the keyring (or the 600 file), device to
/// devices.toml. When editing, a rename moves the password and an empty password field keeps
/// the stored one. `serial_found` (read by "Probar conexión") fills an empty serial field.
/// Returns where the password ended up.
pub fn save(
    dir: &Path,
    secrets: &Secrets,
    form: &DeviceForm,
    channels: u32,
    model: Option<String>,
    serial_found: Option<String>,
    editing: Option<&str>,
) -> Result<Location> {
    let mut f = form.normalized();
    if f.serial.is_empty()
        && let Some(sn) = serial_found
    {
        f.serial = sn.trim().to_ascii_uppercase();
    }
    let mut cfg = Config::load(dir)?;
    if let Err(e) = validate(&f, &cfg.devices, editing) {
        bail!(e);
    }
    let password = if f.password.is_empty() {
        let old = editing.context("falta la clave")?;
        secrets.get(old).context("no encontré la clave guardada")?.0
    } else {
        f.password.clone()
    };
    let location = secrets.set(&f.name, &password).context("no se pudo guardar la clave")?;

    let previous = editing.and_then(|old| cfg.find(old).cloned());
    if let Some(old) = editing
        && old != f.name
    {
        cfg.remove(old);
        secrets.delete(old)?;
    }
    let mut device = f.device(channels);
    device.model = model.or(previous.and_then(|p| p.model));
    cfg.upsert(device);
    cfg.save(dir)?;
    Ok(location)
}

/// Removes a device and its password.
pub fn remove(dir: &Path, secrets: &Secrets, name: &str) -> Result<()> {
    let mut cfg = Config::load(dir)?;
    if cfg.remove(name).is_none() {
        bail!("«{name}» ya no está guardado");
    }
    secrets.delete(name)?;
    cfg.save(dir)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn form(name: &str, host: &str) -> DeviceForm {
        DeviceForm { name: name.into(), host: host.into(), password: "x".into(), ..Default::default() }
    }

    fn dev(name: &str, host: &str) -> Device {
        Device {
            name: name.into(),
            host: host.into(),
            user: "admin".into(),
            channels: 4,
            http_port: 80,
            rtsp_port: 554,
            model: Some("XVR".into()),
            serial: None,
            connect: None,
        }
    }

    #[test]
    fn validation_rules() {
        let existing = vec![dev("dvr-108", "192.168.1.108")];
        assert!(validate(&form("dvr-109", "192.168.1.109"), &existing, None).is_ok());
        assert!(validate(&form("casa", "midvr.ddns.net"), &existing, None).is_ok());
        assert!(validate(&form(" ", "1.2.3.4"), &existing, None).unwrap_err().contains("nombre"));
        assert!(validate(&form("a", "http://1.2.3.4"), &existing, None).unwrap_err().contains("http://"));
        assert!(validate(&form("a", "1.2.3.4:8080"), &existing, None).unwrap_err().contains("puerto"));
        assert!(validate(&form("dvr-108", "10.0.0.1"), &existing, None).unwrap_err().contains("Ya hay"));
        assert!(validate(&form("otro", "192.168.1.108"), &existing, None).unwrap_err().contains("ya está guardado"));
        // Same host on another HTTP port is a different device (port forwarding).
        let other_port = DeviceForm { http_port: 8080, ..form("otro", "192.168.1.108") };
        assert!(validate(&other_port, &existing, None).is_ok());
        // Editing: its own name/host are fine and the password may stay empty.
        let edit = DeviceForm { password: String::new(), ..form("dvr-108", "192.168.1.108") };
        assert!(validate(&edit, &existing, Some("dvr-108")).is_ok());
        assert!(validate(&edit, &existing, None).unwrap_err().contains("clave"));
    }

    #[test]
    fn save_edit_rename_and_remove() {
        let dir = std::env::temp_dir().join(format!("dvrctl-gui-forms-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        // File backend: never the real keyring.
        let secrets = Secrets::file_only(&dir);

        let f = DeviceForm { password: "s3creta".into(), ..form("dvr-108", "192.168.1.108") };
        let loc = save(&dir, &secrets, &f, 4, Some("DH-XVR".into()), None, None).unwrap();
        assert!(matches!(loc, Location::File { .. }));
        let cfg = Config::load(&dir).unwrap();
        assert_eq!(cfg.devices.len(), 1);
        assert_eq!(cfg.devices[0].model.as_deref(), Some("DH-XVR"));
        let toml = std::fs::read_to_string(dir.join("devices.toml")).unwrap();
        assert!(!toml.contains("s3creta"));

        // A serial saved by the CLI must survive edits from the dialog (the form shows it).
        let mut cfg = Config::load(&dir).unwrap();
        cfg.devices[0].serial = Some("SN0001".into());
        cfg.devices[0].connect = Some(Connect::P2p);
        cfg.save(&dir).unwrap();
        let shown = DeviceForm::from_device(&Config::load(&dir).unwrap().devices[0]);
        assert_eq!((shown.serial.as_str(), shown.connect), ("SN0001", Connect::P2p));

        // Rename keeping the password (empty field) and the model (not re-probed).
        let edit = DeviceForm { password: String::new(), name: "entrada".into(), ..shown };
        save(&dir, &secrets, &edit, 4, None, None, Some("dvr-108")).unwrap();
        let cfg = Config::load(&dir).unwrap();
        assert_eq!(cfg.devices.len(), 1);
        assert_eq!(cfg.devices[0].name, "entrada");
        assert_eq!(cfg.devices[0].model.as_deref(), Some("DH-XVR"));
        assert_eq!(cfg.devices[0].serial.as_deref(), Some("SN0001"));
        assert_eq!(cfg.devices[0].connect, Some(Connect::P2p));
        assert_eq!(secrets.get("entrada").unwrap().0, "s3creta");
        assert!(secrets.get("dvr-108").is_err());

        remove(&dir, &secrets, "entrada").unwrap();
        assert!(Config::load(&dir).unwrap().devices.is_empty());
        assert!(secrets.get("entrada").is_err());
        assert!(remove(&dir, &secrets, "entrada").is_err());
    }

    #[test]
    fn serial_and_connection_rules() {
        let existing = vec![Device { serial: Some("ABC0123456789XY".into()), ..dev("dvr-casa", "192.168.1.108") }];
        let p2p = |sn: &str| DeviceForm {
            name: "remoto".into(),
            host: String::new(),
            serial: sn.into(),
            connect: Connect::P2p,
            password: "x".into(),
            ..Default::default()
        };
        // P2P only: no host needed, but a serial is.
        assert!(validate(&p2p("ABC0123456789ZW"), &existing, None).is_ok());
        assert!(validate(&p2p(""), &existing, None).unwrap_err().contains("número de serie"));
        assert!(validate(&p2p("../x"), &existing, None).unwrap_err().contains("letras y números"));
        // Same serial under another name (case does not matter).
        assert!(validate(&p2p("abc0123456789xy"), &existing, None).unwrap_err().contains("dvr-casa"));
        let local_no_host = DeviceForm { connect: Connect::Local, ..p2p("ABC0123456789ZW") };
        assert!(validate(&local_no_host, &existing, None).unwrap_err().contains("local"));
        let nothing = DeviceForm { connect: Connect::Auto, ..p2p("") };
        assert!(validate(&nothing, &existing, None).unwrap_err().contains("host"));
        // Auto with only a serial is fine (it can only go P2P).
        assert!(validate(&DeviceForm { connect: Connect::Auto, ..p2p("ABC0123456789ZW") }, &existing, None).is_ok());
    }

    #[test]
    fn connection_is_stored_only_when_it_differs_from_the_default() {
        let f = DeviceForm { serial: " abc0123456789xy ".into(), ..form("casa", "192.168.1.108") };
        let d = f.device(4);
        assert_eq!((d.serial.as_deref(), d.connect), (Some("ABC0123456789XY"), None));
        assert_eq!(d.connect_mode(), Connect::Auto);
        let local = DeviceForm { connect: Connect::Local, ..f.clone() }.device(4);
        assert_eq!(local.connect, Some(Connect::Local));
        let p2p = DeviceForm { connect: Connect::P2p, ..f.clone() }.device(4);
        assert_eq!(p2p.connect, Some(Connect::P2p));
        let no_sn = form("casa", "192.168.1.108").device(4);
        assert_eq!((no_sn.serial, no_sn.connect), (None, None));
    }

    #[test]
    fn probe_fills_an_empty_serial() {
        let dir = std::env::temp_dir().join(format!("dvrctl-gui-forms-sn-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let secrets = Secrets::file_only(&dir);
        save(&dir, &secrets, &form("casa", "192.168.1.108"), 4, None, Some("sn0042x".into()), None).unwrap();
        let d = &Config::load(&dir).unwrap().devices[0];
        assert_eq!((d.serial.as_deref(), d.connect_mode()), (Some("SN0042X"), Connect::Auto));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
