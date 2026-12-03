//! Launching mpv. Several channels go into one window as a grid (lavfi `xstack`).
//! Muted by default (`m` in mpv unmutes); `--audio` plays sound (in a grid, the channels that
//! carry audio are mixed with `amix`).
//!
//! The RTSP URLs contain the password, so they are NOT passed on the command line
//! (anyone on the machine can read /proc/<pid>/cmdline). They go into 0600 files in
//! `$XDG_RUNTIME_DIR` that mpv reads with `--playlist` / `--include`, and are removed when
//! mpv exits.

use std::fs;
use std::io::Write;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::process::{Child, Command};

use anyhow::{Context, Result, bail};

pub const TILE_W: u32 = 640;
pub const TILE_H: u32 = 360;

#[derive(Debug, Clone)]
pub struct Tile {
    pub title: String,
    pub url: String,
    /// The stream has an audio track (from `DESCRIBE`; only known with `--audio`).
    pub audio: bool,
}

/// One mpv process: public args plus the private files' contents.
#[derive(Debug)]
pub struct MpvPlan {
    pub args: Vec<String>,
    /// Contents of the playlist file (first URL).
    pub playlist: String,
    /// Contents of the include file (`external-file=` for the other URLs), if any.
    pub include: Option<String>,
}

fn common_args(title: &str, sound: bool) -> Vec<String> {
    vec![
        "--profile=low-latency".into(),
        "--rtsp-transport=tcp".into(),
        "--force-window=immediate".into(),
        "--msg-level=all=error".into(),
        format!("--mute={}", if sound { "no" } else { "yes" }),
        format!("--title={title}"),
    ]
}

/// lavfi audio part for a grid: mpv numbers audio tracks `aid1…` in file order, counting only
/// the streams that have audio. `None` when none of them has audio.
pub fn lavfi_audio(audio_tracks: usize) -> Option<String> {
    match audio_tracks {
        0 => None,
        1 => Some("[aid1]anull[ao]".into()),
        n => {
            let inputs: String = (1..=n).map(|i| format!("[aid{i}]")).collect();
            Some(format!("{inputs}amix=inputs={n}:normalize=0[ao]"))
        }
    }
}

/// (columns, rows) for n tiles.
pub fn grid_size(n: usize) -> (usize, usize) {
    let cols = (n as f64).sqrt().ceil().max(1.0) as usize;
    (cols, n.div_ceil(cols))
}

/// lavfi graph that scales every input to a tile and stacks them in a grid.
pub fn lavfi_grid(n: usize) -> String {
    let (cols, _) = grid_size(n);
    let mut graph = String::new();
    for i in 1..=n {
        graph.push_str(&format!(
            "[vid{i}]scale={TILE_W}:{TILE_H}:force_original_aspect_ratio=decrease,\
             pad={TILE_W}:{TILE_H}:(ow-iw)/2:(oh-ih)/2,setsar=1[v{i}];"
        ));
    }
    let inputs: String = (1..=n).map(|i| format!("[v{i}]")).collect();
    let layout: Vec<String> = (0..n)
        .map(|i| format!("{}_{}", (i % cols) as u32 * TILE_W, (i / cols) as u32 * TILE_H))
        .collect();
    graph.push_str(&format!(
        "{inputs}xstack=inputs={n}:layout={}:fill=black[vo]",
        layout.join("|")
    ));
    graph
}

/// All tiles in one window (or a plain window if there is only one).
pub fn grid_plan(tiles: &[Tile], title: &str, sound: bool) -> MpvPlan {
    let mut args = common_args(title, sound);
    let include = if tiles.len() > 1 {
        let mut graph = lavfi_grid(tiles.len());
        let tracks = tiles.iter().filter(|t| t.audio).count();
        if sound && let Some(audio) = lavfi_audio(tracks) {
            graph.push(';');
            graph.push_str(&audio);
        }
        args.push(format!("--lavfi-complex={graph}"));
        let mut inc = String::new();
        for t in &tiles[1..] {
            // mpv's %len% escaping: the value is taken verbatim, whatever it contains.
            inc.push_str(&format!("external-file=%{}%{}\n", t.url.len(), t.url));
        }
        Some(inc)
    } else {
        None
    };
    MpvPlan {
        args,
        playlist: tiles.first().map(|t| format!("{}\n", t.url)).unwrap_or_default(),
        include,
    }
}

/// One window per tile.
pub fn separate_plans(tiles: &[Tile], sound: bool) -> Vec<MpvPlan> {
    tiles
        .iter()
        .map(|t| MpvPlan {
            args: common_args(&t.title, sound),
            playlist: format!("{}\n", t.url),
            include: None,
        })
        .collect()
}

/// Removes the private temp dir when dropped.
struct PrivateDir(PathBuf);

impl Drop for PrivateDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn private_dir() -> Result<PrivateDir> {
    let base = std::env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    let dir = base.join(format!("dvrctl-view-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::DirBuilder::new()
        .mode(0o700)
        .create(&dir)
        .with_context(|| format!("no se pudo crear {}", dir.display()))?;
    Ok(PrivateDir(dir))
}

fn write_secret_file(path: &Path, contents: &str) -> Result<()> {
    let mut f = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
        .with_context(|| format!("no se pudo crear {}", path.display()))?;
    f.write_all(contents.as_bytes())?;
    Ok(())
}

/// Starts every plan and waits for all mpv windows to close.
pub fn run(plans: Vec<MpvPlan>) -> Result<()> {
    let dir = private_dir()?;
    let mut children: Vec<Child> = Vec::new();
    for (i, plan) in plans.iter().enumerate() {
        let playlist = dir.0.join(format!("{i}.m3u"));
        write_secret_file(&playlist, &plan.playlist)?;
        let mut cmd = Command::new("mpv");
        cmd.args(&plan.args);
        if let Some(inc) = &plan.include {
            let path = dir.0.join(format!("{i}.conf"));
            write_secret_file(&path, inc)?;
            cmd.arg(format!("--include={}", path.display()));
        }
        cmd.arg(format!("--playlist={}", playlist.display()));
        let child = cmd.spawn().map_err(|e| {
            if e.kind() == std::io::ErrorKind::NotFound {
                anyhow::anyhow!("no encontré mpv. Instálalo con: sudo pacman -S mpv")
            } else {
                anyhow::anyhow!("no se pudo lanzar mpv: {e}")
            }
        })?;
        children.push(child);
    }

    let grid = plans.len() == 1 && plans[0].include.is_some();
    let mut failed = Vec::new();
    for mut child in children {
        let status = child.wait().context("error esperando a mpv")?;
        if !status.success() {
            failed.push(status.code().map_or("señal".to_string(), |c| c.to_string()));
        }
    }
    if !failed.is_empty() {
        let hint = if grid {
            ". En cuadrícula, si un canal no tiene imagen falla todo: prueba --separate o --channel N"
        } else {
            ""
        };
        bail!("mpv terminó con error (código {}){hint}", failed.join(", "));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn grid_layout() {
        assert_eq!(grid_size(1), (1, 1));
        assert_eq!(grid_size(4), (2, 2));
        assert_eq!(grid_size(8), (3, 3));
        let g = lavfi_grid(4);
        assert!(g.ends_with("[v1][v2][v3][v4]xstack=inputs=4:layout=0_0|640_0|0_360|640_360:fill=black[vo]"), "{g}");
    }

    #[test]
    fn urls_not_in_args() {
        let tiles: Vec<Tile> = (1..=4)
            .map(|i| Tile { title: format!("c{i}"), url: format!("rtsp://admin:SECRETO@h/c?channel={i}"), audio: false })
            .collect();
        let plan = grid_plan(&tiles, "dvr", false);
        assert!(plan.args.iter().all(|a| !a.contains("SECRETO")));
        assert!(plan.playlist.contains("channel=1"));
        let inc = plan.include.unwrap();
        assert_eq!(inc.lines().count(), 3);
        let u = &tiles[1].url;
        assert!(inc.starts_with(&format!("external-file=%{}%{u}\n", u.len())));
    }

    #[test]
    fn muted_by_default_and_audio_mixed_on_request() {
        let tile = |i: u32, audio: bool| Tile { title: format!("c{i}"), url: format!("rtsp://h/{i}"), audio };
        let one = grid_plan(&[tile(1, true)], "x", false);
        assert!(one.args.contains(&"--mute=yes".to_string()));
        assert!(grid_plan(&[tile(1, true)], "x", true).args.contains(&"--mute=no".to_string()));

        let tiles = [tile(1, false), tile(2, true), tile(3, false), tile(4, true)];
        let silent = grid_plan(&tiles, "x", false);
        assert!(!silent.args.iter().any(|a| a.contains("[ao]")));
        let loud = grid_plan(&tiles, "x", true);
        let graph = loud.args.iter().find(|a| a.starts_with("--lavfi-complex=")).unwrap();
        assert!(graph.ends_with(";[aid1][aid2]amix=inputs=2:normalize=0[ao]"), "{graph}");
        assert_eq!(lavfi_audio(1).as_deref(), Some("[aid1]anull[ao]"));
        assert_eq!(lavfi_audio(0), None);
        assert!(separate_plans(&tiles, false).iter().all(|p| p.args.contains(&"--mute=yes".to_string())));
    }
}
