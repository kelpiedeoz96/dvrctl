//! Device passwords: system keyring (Secret Service) with a 0600-file fallback.
//!
//! Passwords never go into `devices.toml`. If the keyring is unavailable they are stored in
//! `credentials.toml` (mode 600) and the caller is told so, so it can warn the user.

use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use keyring_core::{Entry, Error as KrError};

use crate::config::write_private;

pub const SERVICE: &str = "dvrctl";
pub const CREDENTIALS_FILE: &str = "credentials.toml";

/// Where a password ended up / came from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Location {
    Keyring,
    /// Fallback file; `reason` explains why the keyring was not used.
    File { path: PathBuf, reason: String },
}

pub struct Secrets {
    file: PathBuf,
    /// `Err(reason)` when the keyring cannot be used at all.
    keyring: Result<(), String>,
}

impl Secrets {
    /// Opens the store. `DVRCTL_SECRET_BACKEND=file` forces the file (used by the tests so
    /// they never touch the real keyring).
    pub fn open(config_dir: &Path) -> Self {
        let file = config_dir.join(CREDENTIALS_FILE);
        let forced_file = std::env::var("DVRCTL_SECRET_BACKEND").is_ok_and(|v| v == "file");
        let keyring = if forced_file {
            Err("DVRCTL_SECRET_BACKEND=file".to_string())
        } else {
            match dbus_secret_service_keyring_store::Store::new() {
                Ok(store) => {
                    keyring_core::set_default_store(store);
                    Ok(())
                }
                Err(e) => Err(describe(&e)),
            }
        };
        Secrets { file, keyring }
    }

    /// File-only store (for tests).
    pub fn file_only(config_dir: &Path) -> Self {
        Secrets {
            file: config_dir.join(CREDENTIALS_FILE),
            keyring: Err("solo archivo".into()),
        }
    }

    pub fn set(&self, account: &str, password: &str) -> Result<Location> {
        let reason = match &self.keyring {
            Ok(()) => match entry(account).and_then(|e| e.set_password(password)) {
                Ok(()) => {
                    // If it was in the fallback file before, drop that copy.
                    let _ = self.file_remove(account);
                    return Ok(Location::Keyring);
                }
                Err(e) => describe(&e),
            },
            Err(reason) => reason.clone(),
        };
        self.file_set(account, password)?;
        Ok(Location::File { path: self.file.clone(), reason })
    }

    pub fn get(&self, account: &str) -> Result<(String, Location)> {
        let reason = match &self.keyring {
            Ok(()) => match entry(account).and_then(|e| e.get_password()) {
                Ok(pw) => return Ok((pw, Location::Keyring)),
                Err(KrError::NoEntry) => "no está en el keyring".to_string(),
                Err(e) => describe(&e),
            },
            Err(reason) => reason.clone(),
        };
        match self.file_get(account)? {
            Some(pw) => Ok((pw, Location::File { path: self.file.clone(), reason })),
            None => bail!(
                "no hay clave guardada para «{account}» ({reason}). Vuelve a añadirlo con `dvrctl add`"
            ),
        }
    }

    pub fn delete(&self, account: &str) -> Result<()> {
        if self.keyring.is_ok() {
            match entry(account).and_then(|e| e.delete_credential()) {
                Ok(()) | Err(KrError::NoEntry) => {}
                Err(e) => eprintln!("aviso: no se pudo borrar la clave del keyring: {}", describe(&e)),
            }
        }
        self.file_remove(account)
    }

    fn read_file(&self) -> Result<BTreeMap<String, String>> {
        let text = match fs::read_to_string(&self.file) {
            Ok(t) => t,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(BTreeMap::new()),
            Err(e) => return Err(e).with_context(|| format!("no se pudo leer {}", self.file.display())),
        };
        let mode = fs::metadata(&self.file)?.permissions().mode();
        if mode & 0o077 != 0 {
            fs::set_permissions(&self.file, fs::Permissions::from_mode(0o600))
                .with_context(|| format!("no se pudo corregir permisos de {}", self.file.display()))?;
            eprintln!(
                "aviso: {} tenía permisos {:o}; los cambié a 600",
                self.file.display(),
                mode & 0o777
            );
        }
        #[derive(serde::Deserialize, Default)]
        struct File {
            #[serde(default)]
            passwords: BTreeMap<String, String>,
        }
        let f: File = toml::from_str(&text)
            .with_context(|| format!("{} tiene un formato inválido", self.file.display()))?;
        Ok(f.passwords)
    }

    fn write_file(&self, map: &BTreeMap<String, String>) -> Result<()> {
        #[derive(serde::Serialize)]
        struct File<'a> {
            passwords: &'a BTreeMap<String, String>,
        }
        let text = format!(
            "# Claves de dvrctl (fallback sin keyring). No compartir. Permisos 600.\n{}",
            toml::to_string(&File { passwords: map })?
        );
        write_private(&self.file, &text, 0o600)
    }

    fn file_get(&self, account: &str) -> Result<Option<String>> {
        Ok(self.read_file()?.remove(account))
    }

    fn file_set(&self, account: &str, password: &str) -> Result<()> {
        let mut map = self.read_file()?;
        map.insert(account.to_string(), password.to_string());
        self.write_file(&map)
    }

    fn file_remove(&self, account: &str) -> Result<()> {
        if !self.file.exists() {
            return Ok(());
        }
        let mut map = self.read_file()?;
        if map.remove(account).is_some() {
            self.write_file(&map)?;
        }
        Ok(())
    }
}

fn entry(account: &str) -> keyring_core::Result<Entry> {
    Entry::new(SERVICE, account)
}

fn describe(e: &KrError) -> String {
    match e {
        KrError::NoStorageAccess(inner) | KrError::PlatformFailure(inner) => {
            format!("keyring del sistema no disponible: {inner}")
        }
        other => format!("error del keyring: {other}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_fallback_is_private() {
        let dir = crate::test_util::temp_dir("secrets");
        let s = Secrets::file_only(&dir);
        let loc = s.set("dvr-108", "s3cr=t\"x").unwrap();
        assert!(matches!(loc, Location::File { .. }));
        let mode = fs::metadata(dir.join(CREDENTIALS_FILE)).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
        assert_eq!(s.get("dvr-108").unwrap().0, "s3cr=t\"x");
        s.delete("dvr-108").unwrap();
        assert!(s.get("dvr-108").is_err());
    }

    #[test]
    fn fixes_loose_permissions() {
        let dir = crate::test_util::temp_dir("secrets-perms");
        let s = Secrets::file_only(&dir);
        s.set("a", "b").unwrap();
        let path = dir.join(CREDENTIALS_FILE);
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
        assert_eq!(s.get("a").unwrap().0, "b");
        assert_eq!(fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
    }
}
