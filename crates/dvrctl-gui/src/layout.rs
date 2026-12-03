//! Grid layouts (pure logic, no GTK).

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum Layout {
    #[serde(rename = "1")]
    One,
    #[serde(rename = "2")]
    Two,
    #[serde(rename = "3")]
    Three,
    #[default]
    #[serde(rename = "4")]
    Four,
    #[serde(rename = "9")]
    Nine,
    #[serde(rename = "16")]
    Sixteen,
    #[serde(rename = "todas")]
    All,
}

/// A cell's position in a homogeneous gtk::Grid.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Place {
    pub col: i32,
    pub row: i32,
    pub width: i32,
    pub height: i32,
}

const fn place(col: i32, row: i32, width: i32, height: i32) -> Place {
    Place { col, row, width, height }
}

fn square(side: i32) -> Vec<Place> {
    (0..side * side).map(|i| place(i % side, i / side, 1, 1)).collect()
}

impl Layout {
    pub const ALL: [Layout; 7] =
        [Layout::One, Layout::Two, Layout::Three, Layout::Four, Layout::Nine, Layout::Sixteen, Layout::All];

    pub fn label(self) -> &'static str {
        match self {
            Layout::One => "1",
            Layout::Two => "2",
            Layout::Three => "3",
            Layout::Four => "4",
            Layout::Nine => "9",
            Layout::Sixteen => "16",
            Layout::All => "Todas",
        }
    }

    /// Cell positions. `total_channels` only matters for `All` (smallest square fitting them).
    pub fn places(self, total_channels: usize) -> Vec<Place> {
        match self {
            Layout::One => vec![place(0, 0, 1, 1)],
            Layout::Two => vec![place(0, 0, 1, 1), place(1, 0, 1, 1)],
            // One large cell (2/3 wide, full height) plus two stacked on the right.
            Layout::Three => vec![place(0, 0, 2, 2), place(2, 0, 1, 1), place(2, 1, 1, 1)],
            Layout::Four => square(2),
            Layout::Nine => square(3),
            Layout::Sixteen => square(4),
            Layout::All => {
                let n = total_channels.max(1);
                let side = (n as f64).sqrt().ceil() as i32;
                square(side)
            }
        }
    }
}

/// Cell where a channel opened from the tree goes: the selected one if empty, otherwise the
/// first empty one, otherwise the selected one (replacing it).
pub fn pick_target(selected: usize, occupied: &[bool]) -> usize {
    if occupied.get(selected) == Some(&false) {
        return selected;
    }
    occupied
        .iter()
        .position(|o| !o)
        .unwrap_or(selected.min(occupied.len().saturating_sub(1)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cell_counts() {
        let counts: Vec<usize> = Layout::ALL.iter().map(|l| l.places(8).len()).collect();
        assert_eq!(counts, vec![1, 2, 3, 4, 9, 16, 9]);
        assert_eq!(Layout::All.places(0).len(), 1);
        assert_eq!(Layout::All.places(4).len(), 4);
        assert_eq!(Layout::All.places(17).len(), 25);
    }

    #[test]
    fn places_do_not_overlap() {
        for layout in Layout::ALL {
            let places = layout.places(8);
            let mut used = std::collections::HashSet::new();
            for p in &places {
                for c in p.col..p.col + p.width {
                    for r in p.row..p.row + p.height {
                        assert!(used.insert((c, r)), "{layout:?} solapa en {c},{r}");
                    }
                }
            }
        }
    }

    #[test]
    fn three_is_big_plus_two() {
        let p = Layout::Three.places(0);
        assert_eq!(p[0], place(0, 0, 2, 2));
        assert_eq!(p[1], place(2, 0, 1, 1));
        assert_eq!(p[2], place(2, 1, 1, 1));
    }

    #[test]
    fn target_cell() {
        assert_eq!(pick_target(2, &[true, false, false, true]), 2);
        assert_eq!(pick_target(0, &[true, false, false, true]), 1);
        assert_eq!(pick_target(3, &[true, true, true, true]), 3);
        assert_eq!(pick_target(9, &[true, true]), 1);
    }

    #[test]
    fn serde_names() {
        #[derive(Serialize, Deserialize)]
        struct W {
            l: Layout,
        }
        assert_eq!(toml::to_string(&W { l: Layout::All }).unwrap().trim(), "l = \"todas\"");
        let w: W = toml::from_str("l = \"9\"").unwrap();
        assert_eq!(w.l, Layout::Nine);
    }
}
