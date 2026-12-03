//! go2rtc config generation.
//!
//! The YAML contains passwords, so the file is written with mode 600 and its contents are
//! never printed. It is overwritten in place (same inode) because Docker bind mounts of a
//! single file would keep seeing the old file after a rename.

use std::fs;
use std::io::Write;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};

use crate::config::Device;
use crate::rtsp::{self, Stream};

pub const DEFAULT_WEB: &str = "http://localhost:1984";

/// `dvr-108_ch1` (main) or `dvr-108_ch1_sub`.
pub fn stream_name(device: &Device, channel: u32, stream: Stream) -> String {
    match stream {
        Stream::Main => format!("{}_ch{channel}", device.name),
        Stream::Sub => format!("{}_ch{channel}_sub", device.name),
    }
}

/// YAML single-quoted scalar: only `'` needs escaping (as `''`).
fn yaml_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "''"))
}

/// Renders the whole go2rtc.yaml for the given devices and their passwords.
pub fn render(devices: &[(&Device, String)]) -> String {
    let mut out = String::from(
        "# Generado por dvrctl (`dvrctl go2rtc`). Contiene claves: mantener con permisos 600.\n\
         # Se regenera entero: los cambios a mano se pierden (queda copia en .bak).\n\
         streams:\n",
    );
    for (device, password) in devices {
        out.push_str(&format!("  # {} ({}) — {} canales\n", device.name, device.host, device.channels));
        for ch in 1..=device.channels {
            for stream in [Stream::Main, Stream::Sub] {
                out.push_str(&format!(
                    "  {}: {}\n",
                    yaml_quote(&stream_name(device, ch, stream)),
                    yaml_quote(&rtsp::url(device, password, ch, stream))
                ));
            }
        }
    }
    out
}

/// Multi-view page with all substreams of a device.
pub fn multiview_url(web: &str, device: &Device) -> String {
    let srcs: Vec<String> = (1..=device.channels)
        .map(|ch| format!("src={}", rtsp::encode_userinfo(&stream_name(device, ch, Stream::Sub))))
        .collect();
    format!("{}/stream.html?{}", web.trim_end_matches('/'), srcs.join("&"))
}

/// `~/go2rtc/go2rtc.yaml`.
pub fn default_path() -> Result<PathBuf> {
    let home = std::env::var_os("HOME").context("no está definida $HOME; indica la ruta con --out")?;
    Ok(PathBuf::from(home).join("go2rtc").join("go2rtc.yaml"))
}

#[derive(Debug, PartialEq, Eq)]
pub enum WriteOutcome {
    Created,
    Unchanged,
    /// Overwritten; the previous contents are in `backup`.
    Replaced { backup: PathBuf },
}

/// Writes `contents` to `path` with mode 600. If the file exists with different contents,
/// `confirm` is asked first; on yes, the old file is copied to `<path>.bak` (also 600).
pub fn write_config(
    path: &Path,
    contents: &str,
    confirm: impl FnOnce() -> Result<bool>,
) -> Result<WriteOutcome> {
    let existing = match fs::read_to_string(path) {
        Ok(text) => Some(text),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(e).with_context(|| format!("no se pudo leer {}", path.display())),
    };

    let Some(old) = existing else {
        if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
            fs::create_dir_all(dir).with_context(|| format!("no se pudo crear {}", dir.display()))?;
        }
        write_in_place(path, contents, true)?;
        return Ok(WriteOutcome::Created);
    };

    if old == contents {
        restrict(path)?;
        return Ok(WriteOutcome::Unchanged);
    }
    if !confirm()? {
        bail!("no se sobrescribió {}", path.display());
    }

    let mut backup = path.as_os_str().to_owned();
    backup.push(".bak");
    let backup = PathBuf::from(backup);
    let _ = fs::remove_file(&backup);
    write_in_place(&backup, &old, true)
        .with_context(|| format!("no se pudo crear la copia {}", backup.display()))?;
    write_in_place(path, contents, false)?;
    Ok(WriteOutcome::Replaced { backup })
}

fn write_in_place(path: &Path, contents: &str, create_new: bool) -> Result<()> {
    let mut opts = fs::OpenOptions::new();
    opts.write(true).mode(0o600);
    if create_new {
        opts.create_new(true);
    } else {
        opts.truncate(true);
    }
    let mut f = opts.open(path).with_context(|| format!("no se pudo escribir {}", path.display()))?;
    // mode() only applies on creation; enforce 600 on existing files too.
    f.set_permissions(fs::Permissions::from_mode(0o600))
        .with_context(|| format!("no se pudieron poner permisos 600 a {}", path.display()))?;
    f.write_all(contents.as_bytes())
        .with_context(|| format!("no se pudo escribir {}", path.display()))?;
    f.sync_all()?;
    Ok(())
}

fn restrict(path: &Path) -> Result<()> {
    fs::set_permissions(path, fs::Permissions::from_mode(0o600))
        .with_context(|| format!("no se pudieron poner permisos 600 a {}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::MetadataExt;

    fn dev(name: &str, host: &str, channels: u32) -> Device {
        Device {
            name: name.into(),
            host: host.into(),
            user: "admin".into(),
            channels,
            http_port: 80,
            rtsp_port: 554,
            model: None,
            serial: None,
            connect: None,
        }
    }

    #[test]
    fn renders_streams_and_multiview() {
        let a = dev("dvr-108", "192.168.1.108", 2);
        let b = dev("dvr-109", "192.168.1.109", 1);
        let yaml = render(&[(&a, "p'w".into()), (&b, "x".into())]);
        assert!(yaml.contains(
            "  'dvr-108_ch1': 'rtsp://admin:p%27w@192.168.1.108:554/cam/realmonitor?channel=1&subtype=0'\n"
        ), "{yaml}");
        assert!(yaml.contains("  'dvr-108_ch2_sub': 'rtsp://admin:p%27w@192.168.1.108:554/cam/realmonitor?channel=2&subtype=1'\n"));
        assert!(yaml.contains("'dvr-109_ch1_sub'"));
        assert_eq!(yaml.matches("rtsp://").count(), 6);
        assert_eq!(
            multiview_url("http://localhost:1984/", &a),
            "http://localhost:1984/stream.html?src=dvr-108_ch1_sub&src=dvr-108_ch2_sub"
        );
    }

    #[test]
    fn yaml_quoting() {
        assert_eq!(yaml_quote("a'b"), "'a''b'");
    }

    #[test]
    fn write_create_confirm_and_backup() {
        let dir = crate::test_util::temp_dir("go2rtc");
        let path = dir.join("sub").join("go2rtc.yaml");
        let mode = |p: &Path| fs::metadata(p).unwrap().permissions().mode() & 0o777;

        assert_eq!(write_config(&path, "v1", || panic!("no debe preguntar")).unwrap(), WriteOutcome::Created);
        assert_eq!(mode(&path), 0o600);
        let inode = fs::metadata(&path).unwrap().ino();

        assert_eq!(write_config(&path, "v1", || panic!("no debe preguntar")).unwrap(), WriteOutcome::Unchanged);

        assert!(write_config(&path, "v2", || Ok(false)).is_err());
        assert_eq!(fs::read_to_string(&path).unwrap(), "v1");

        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
        let out = write_config(&path, "v2", || Ok(true)).unwrap();
        let WriteOutcome::Replaced { backup } = out else { panic!("{out:?}") };
        assert_eq!(fs::read_to_string(&path).unwrap(), "v2");
        assert_eq!(fs::read_to_string(&backup).unwrap(), "v1");
        assert_eq!(mode(&path), 0o600);
        assert_eq!(mode(&backup), 0o600);
        assert_eq!(fs::metadata(&path).unwrap().ino(), inode, "debe conservar el inode");
    }
}
