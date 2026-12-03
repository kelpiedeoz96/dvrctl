//! `DVRCTL_GUI_SCRIPT`: timed debug actions, to test the GUI without clicking.
//!
//! Format: `segundos:acción; segundos:acción; ...`, e.g.
//! `5:max 0; 15:restaurar; 20:calidad hd; 25:celda 1 sd; 30:layout 9; 35:cortar-p2p; 40:salir`

use crate::layout::Layout;
use crate::session::Quality;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Step {
    /// Toggle maximize of a cell (like a double click).
    Maximize(usize),
    Restore,
    Quality(Quality),
    /// Per-cell quality; `None` = follow the global one.
    CellQuality(usize, Option<Quality>),
    Layout(Layout),
    Open(usize, String, u32),
    /// Opens the "Añadir dispositivo" dialog.
    AddDialog,
    /// Opens "Buscar en la red" (scans the local network, read-only).
    SearchDialog,
    /// Closes every P2P tunnel, as if they had dropped (reconnection test).
    DropTunnels,
    /// Speaker of a cell on/off (like clicking it).
    Sound(usize, bool),
    /// Volume of a cell, in %.
    Volume(usize, u8),
    /// Saves the window as a PNG (for docs: no compositor effects, no cursor).
    Capture(String),
    Quit,
}

pub fn parse(script: &str) -> Result<Vec<(u64, Step)>, String> {
    let mut out = Vec::new();
    for part in script.split(';').map(str::trim).filter(|p| !p.is_empty()) {
        let (secs, action) = part
            .split_once(':')
            .ok_or_else(|| format!("«{part}»: falta «segundos:»"))?;
        let secs: u64 = secs.trim().parse().map_err(|_| format!("«{part}»: segundos inválidos"))?;
        let words: Vec<&str> = action.split_whitespace().collect();
        let index = |w: Option<&&str>| -> Result<usize, String> {
            w.and_then(|s| s.parse().ok()).ok_or_else(|| format!("«{part}»: falta el número de celda"))
        };
        let step = match words.as_slice() {
            ["max", rest @ ..] => Step::Maximize(index(rest.first())?),
            ["restaurar"] => Step::Restore,
            ["calidad", q] => Step::Quality(
                Quality::from_token(q).ok_or_else(|| format!("«{part}»: calidad auto|sd|hd"))?,
            ),
            ["celda", n, q] => {
                let q = match *q {
                    "global" => None,
                    other => Some(
                        Quality::from_token(other)
                            .ok_or_else(|| format!("«{part}»: calidad global|auto|sd|hd"))?,
                    ),
                };
                Step::CellQuality(index(Some(n))?, q)
            }
            ["layout", l] => Step::Layout(
                Layout::ALL
                    .into_iter()
                    .find(|x| x.label().eq_ignore_ascii_case(l))
                    .ok_or_else(|| format!("«{part}»: layout 1|2|3|4|9|16|todas"))?,
            ),
            ["abrir", n, target] => {
                let (dev, ch) = target
                    .rsplit_once(':')
                    .and_then(|(d, c)| Some((d.to_string(), c.parse().ok()?)))
                    .ok_or_else(|| format!("«{part}»: usa abrir <celda> <equipo>:<canal>"))?;
                Step::Open(index(Some(n))?, dev, ch)
            }
            ["añadir"] => Step::AddDialog,
            ["buscar"] => Step::SearchDialog,
            ["cortar-p2p"] => Step::DropTunnels,
            ["sonido", n, v @ ("on" | "off")] => Step::Sound(index(Some(n))?, *v == "on"),
            ["volumen", n, v] => Step::Volume(
                index(Some(n))?,
                v.parse().ok().filter(|v| *v <= 150).ok_or_else(|| format!("«{part}»: volumen 0–150"))?,
            ),
            ["captura", path] => Step::Capture(path.to_string()),
            ["salir"] => Step::Quit,
            _ => return Err(format!("«{part}»: acción desconocida")),
        };
        out.push((secs, step));
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_all_steps() {
        let s = parse("5:max 0; 15:restaurar; 20:calidad hd; 25:celda 1 sd; 26:celda 1 global; 30:layout todas; 31:abrir 2 dvr-108:3; 32:añadir; 33:buscar; 34:cortar-p2p; 35:sonido 1 on; 36:volumen 1 60; 37:sonido 1 off; 38:captura /tmp/x.png; 40:salir").unwrap();
        assert_eq!(
            s,
            vec![
                (5, Step::Maximize(0)),
                (15, Step::Restore),
                (20, Step::Quality(Quality::Hd)),
                (25, Step::CellQuality(1, Some(Quality::Sd))),
                (26, Step::CellQuality(1, None)),
                (30, Step::Layout(Layout::All)),
                (31, Step::Open(2, "dvr-108".into(), 3)),
                (32, Step::AddDialog),
                (33, Step::SearchDialog),
                (34, Step::DropTunnels),
                (35, Step::Sound(1, true)),
                (36, Step::Volume(1, 60)),
                (37, Step::Sound(1, false)),
                (38, Step::Capture("/tmp/x.png".into())),
                (40, Step::Quit),
            ]
        );
    }

    #[test]
    fn reports_errors() {
        assert!(parse("max 0").is_err());
        assert!(parse("x:max 0").is_err());
        assert!(parse("1:calidad ultra").is_err());
        assert!(parse("1:bailar").is_err());
        assert!(parse("1:volumen 0 200").is_err());
        assert!(parse("1:sonido 0 quizás").is_err());
        assert_eq!(parse("  ").unwrap(), vec![]);
    }
}
