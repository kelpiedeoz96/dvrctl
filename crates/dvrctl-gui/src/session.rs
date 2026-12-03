//! Video quality choice and GUI preferences in `~/.config/dvrctl/gui.toml` (no secrets).

use std::path::Path;

use anyhow::{Context, Result};
use dvrctl_core::config::Device;
use serde::{Deserialize, Serialize};

use crate::layout::Layout;

pub const FILE: &str = "gui.toml";

/// HD = main stream (subtype 0), SD = substream (subtype 1).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Quality {
    /// SD in the grid, HD when the cell is maximized.
    #[default]
    Auto,
    Sd,
    Hd,
}

impl Quality {
    pub const ALL: [Quality; 3] = [Quality::Auto, Quality::Sd, Quality::Hd];

    pub fn label(self) -> &'static str {
        match self {
            Quality::Auto => "Auto",
            Quality::Sd => "SD",
            Quality::Hd => "HD",
        }
    }

    /// Token used in the per-cell menu action ("global" = no override).
    pub fn to_token(q: Option<Quality>) -> &'static str {
        match q {
            None => "global",
            Some(Quality::Auto) => "auto",
            Some(Quality::Sd) => "sd",
            Some(Quality::Hd) => "hd",
        }
    }

    pub fn from_token(s: &str) -> Option<Quality> {
        match s {
            "auto" => Some(Quality::Auto),
            "sd" => Some(Quality::Sd),
            "hd" => Some(Quality::Hd),
            _ => None,
        }
    }
}

/// Whether a cell should play the main stream (HD).
/// The cell's own choice wins over the global one.
pub fn wants_main(global: Quality, cell: Option<Quality>, maximized: bool) -> bool {
    match cell.unwrap_or(global) {
        Quality::Sd => false,
        Quality::Hd => true,
        Quality::Auto => maximized,
    }
}

pub fn stream_label(main: bool) -> &'static str {
    if main { "HD" } else { "SD" }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CellPrefs {
    pub index: usize,
    /// Absent = follow the global choice.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quality: Option<Quality>,
    /// Channel open in the cell when the app was closed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub channel: Option<u32>,
}

/// Sound of one channel (only channels with audio, and only once touched).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChannelAudio {
    pub device: String,
    pub channel: u32,
    /// 0–150 %.
    pub volume: u8,
    /// Playing when the app was closed (at most one channel: only one cell sounds at a time).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub on: bool,
}

pub const DEFAULT_VOLUME: u8 = 100;
pub const MAX_VOLUME: u8 = 150;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct WindowState {
    pub width: i32,
    pub height: i32,
    #[serde(default)]
    pub maximized: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Session {
    #[serde(default)]
    pub quality: Quality,
    #[serde(default)]
    pub layout: Layout,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub window: Option<WindowState>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub cells: Vec<CellPrefs>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub audio: Vec<ChannelAudio>,
}

impl Session {
    /// Loads gui.toml. A missing file gives defaults; an unreadable one gives defaults plus a
    /// warning (the GUI must open anyway).
    pub fn load(dir: &Path) -> (Session, Option<String>) {
        let path = dir.join(FILE);
        match std::fs::read_to_string(&path) {
            Ok(text) => match toml::from_str(&text) {
                Ok(s) => (s, None),
                Err(e) => (
                    Session::default(),
                    Some(format!("{} no es válido ({e}); uso valores por defecto", path.display())),
                ),
            },
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => (Session::default(), None),
            Err(e) => (Session::default(), Some(format!("no se pudo leer {}: {e}", path.display()))),
        }
    }

    pub fn save(&self, dir: &Path) -> Result<()> {
        let text = format!(
            "# Preferencias de dvrctl-gui (sin claves).\n{}",
            toml::to_string_pretty(self).context("no se pudo serializar gui.toml")?
        );
        dvrctl_core::config::write_private(&dir.join(FILE), &text, 0o644)
    }

    /// (on, volume %) saved for a channel; muted at 100 % by default.
    pub fn audio_of(&self, device: &str, channel: u32) -> (bool, u8) {
        self.audio
            .iter()
            .find(|a| a.device == device && a.channel == channel)
            .map_or((false, DEFAULT_VOLUME), |a| (a.on, a.volume))
    }

    /// Remembers a channel's sound. Turning one on turns every other channel off.
    pub fn set_audio(&mut self, device: &str, channel: u32, on: bool, volume: u8) {
        if on {
            for a in &mut self.audio {
                a.on = false;
            }
        }
        let volume = volume.min(MAX_VOLUME);
        match self.audio.iter_mut().find(|a| a.device == device && a.channel == channel) {
            Some(a) => {
                a.on = on;
                a.volume = volume;
            }
            None => self.audio.push(ChannelAudio { device: device.to_string(), channel, volume, on }),
        }
        // Nothing worth keeping for an untouched, muted channel at the default volume.
        self.audio.retain(|a| a.on || a.volume != DEFAULT_VOLUME);
    }

    pub fn cell_quality(&self, index: usize) -> Option<Quality> {
        self.cells.iter().find(|c| c.index == index).and_then(|c| c.quality)
    }

    /// Channels to reopen at start: (cell, device, channel). Cells whose device no longer
    /// exists (or lost that channel), or that do not fit the layout, stay empty; the second
    /// list explains what was skipped.
    pub fn restore_plan(&self, devices: &[Device], cell_count: usize) -> (Vec<(usize, String, u32)>, Vec<String>) {
        let mut open = Vec::new();
        let mut skipped = Vec::new();
        for c in &self.cells {
            let (Some(name), Some(channel)) = (&c.device, c.channel) else { continue };
            if c.index >= cell_count {
                continue;
            }
            match devices.iter().find(|d| &d.name == name) {
                Some(d) if channel >= 1 && channel <= d.channels => open.push((c.index, name.clone(), channel)),
                Some(_) => skipped.push(format!("celda {}: {name} ya no tiene el canal {channel}", c.index)),
                None => skipped.push(format!("celda {}: {name} ya no está guardado", c.index)),
            }
        }
        (open, skipped)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn effective_quality() {
        use Quality::*;
        // Global Auto: SD in the grid, HD maximized.
        assert!(!wants_main(Auto, None, false));
        assert!(wants_main(Auto, None, true));
        // Global SD/HD forced, even when maximized.
        assert!(!wants_main(Sd, None, true));
        assert!(wants_main(Hd, None, false));
        // The cell overrides the global.
        assert!(wants_main(Sd, Some(Hd), false));
        assert!(!wants_main(Hd, Some(Sd), true));
        assert!(wants_main(Sd, Some(Auto), true));
        assert!(!wants_main(Hd, Some(Auto), false));
    }

    #[test]
    fn tokens_roundtrip() {
        for q in [None, Some(Quality::Auto), Some(Quality::Sd), Some(Quality::Hd)] {
            assert_eq!(Quality::from_token(Quality::to_token(q)), q);
        }
    }

    #[test]
    fn reads_older_gui_toml() {
        // Format written by milestone 3b (no layout/window/device fields).
        let old = "quality = \"hd\"\n[[cells]]\nindex = 0\nquality = \"sd\"\n";
        let s: Session = toml::from_str(old).unwrap();
        assert_eq!(s.quality, Quality::Hd);
        assert_eq!(s.layout, Layout::Four);
        assert_eq!(s.cell_quality(0), Some(Quality::Sd));
        assert!(s.window.is_none());
    }

    #[test]
    fn restore_skips_missing_devices() {
        let dev = |name: &str, channels| Device {
            name: name.into(),
            host: "h".into(),
            user: "admin".into(),
            channels,
            http_port: 80,
            rtsp_port: 554,
            model: None,
            serial: None,
            connect: None,
        };
        let cell = |index, device: &str, channel| CellPrefs {
            index,
            device: Some(device.into()),
            channel: Some(channel),
            ..Default::default()
        };
        let s = Session {
            cells: vec![
                cell(0, "dvr-108", 1),
                cell(1, "borrado", 2),
                cell(2, "dvr-108", 9),
                cell(5, "dvr-108", 2),
                CellPrefs { index: 3, quality: Some(Quality::Sd), ..Default::default() },
            ],
            ..Default::default()
        };
        let (open, skipped) = s.restore_plan(&[dev("dvr-108", 4)], 4);
        assert_eq!(open, vec![(0, "dvr-108".to_string(), 1)]);
        assert_eq!(skipped.len(), 2, "{skipped:?}");
        assert!(skipped[0].contains("borrado"));
        assert!(skipped[1].contains("canal 9"));
    }

    #[test]
    fn save_load_roundtrip() {
        let dir = std::env::temp_dir().join(format!("dvrctl-gui-session-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        assert_eq!(Session::load(&dir), (Session::default(), None));

        let s = Session {
            quality: Quality::Hd,
            layout: Layout::Nine,
            window: Some(WindowState { width: 1500, height: 900, maximized: true }),
            cells: vec![
                CellPrefs { index: 0, device: Some("dvr-108".into()), channel: Some(1), ..Default::default() },
                CellPrefs { index: 3, quality: Some(Quality::Hd), ..Default::default() },
            ],
            audio: vec![ChannelAudio { device: "dvr-remoto".into(), channel: 5, volume: 70, on: true }],
        };
        s.save(&dir).unwrap();
        let text = std::fs::read_to_string(dir.join(FILE)).unwrap();
        assert!(text.contains("quality = \"hd\""), "{text}");

        let (loaded, warn) = Session::load(&dir);
        assert!(warn.is_none());
        assert_eq!(loaded, s);
        assert_eq!(loaded.cell_quality(3), Some(Quality::Hd));
        assert_eq!(loaded.cell_quality(0), None);
        assert_eq!(loaded.layout, Layout::Nine);

        std::fs::write(dir.join(FILE), "quality = 7").unwrap();
        let (loaded, warn) = Session::load(&dir);
        assert_eq!(loaded, Session::default());
        assert!(warn.is_some());
    }

    #[test]
    fn audio_per_channel_only_one_on() {
        let mut s = Session::default();
        assert_eq!(s.audio_of("dvr-remoto", 5), (false, 100));
        s.set_audio("dvr-remoto", 5, true, 80);
        s.set_audio("casa", 1, false, 40);
        assert_eq!(s.audio_of("dvr-remoto", 5), (true, 80));
        // Turning another channel on turns dvr-remoto 5 off, keeping its volume.
        s.set_audio("casa", 1, true, 40);
        assert_eq!(s.audio_of("dvr-remoto", 5), (false, 80));
        assert_eq!(s.audio.iter().filter(|a| a.on).count(), 1);
        s.set_audio("x", 1, false, 250);
        assert_eq!(s.audio_of("x", 1), (false, MAX_VOLUME));
        // Muted at the default volume: nothing stored.
        s.set_audio("x", 1, false, DEFAULT_VOLUME);
        assert!(s.audio.iter().all(|a| a.device != "x"));

        let text = toml::to_string_pretty(&s).unwrap();
        let back: Session = toml::from_str(&text).unwrap();
        assert_eq!(back, s);
        // Old gui.toml files without [[audio]] still load.
        assert!(toml::from_str::<Session>("quality = \"sd\"").unwrap().audio.is_empty());
    }
}
