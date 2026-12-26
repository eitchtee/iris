//! Where the session toolbar docks and what it shows while collapsed, shared by every window.

use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::{fs, mem};

use gpui::Context;
use serde::{Deserialize, Serialize};
use tempfile::NamedTempFile;

pub const CENTER: f32 = 0.5;
/// How far along a border a drag can take the toolbar.
const DRAG_RANGE: (f32, f32) = (0.05, 0.95);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolbarEdge {
    #[default]
    Top,
    Bottom,
    Left,
    Right,
}

impl ToolbarEdge {
    pub fn is_vertical(self) -> bool {
        matches!(self, Self::Left | Self::Right)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct CollapsedItems {
    pub monitors: bool,
    /// Has no effect. Kept for the files that have it.
    pub stats: bool,
    pub capture_status: bool,
    pub disconnect: bool,
}

impl Default for CollapsedItems {
    fn default() -> Self {
        Self {
            monitors: true,
            stats: true,
            capture_status: true,
            disconnect: false,
        }
    }
}

impl CollapsedItems {
    pub fn any(&self) -> bool {
        self.monitors || self.capture_status || self.disconnect
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ToolbarPrefs {
    pub edge: ToolbarEdge,
    /// Along the edge, from 0.0 at its left or top end to 1.0.
    pub position: f32,
    pub collapsed_items: CollapsedItems,
}

impl Default for ToolbarPrefs {
    fn default() -> Self {
        Self {
            edge: ToolbarEdge::default(),
            position: CENTER,
            collapsed_items: CollapsedItems::default(),
        }
    }
}

/// The preferences in use, and their file. Windows observe it to follow changes.
pub struct ToolbarPrefsStore {
    path: PathBuf,
    prefs: ToolbarPrefs,
}

impl ToolbarPrefsStore {
    /// A missing or damaged file gives the defaults.
    pub fn load(dir: &Path) -> Self {
        let path = dir.join("toolbar_prefs.json");
        let saved = fs::read(&path).ok();
        let mut prefs: ToolbarPrefs = saved
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default();
        prefs.position = prefs.position.clamp(0.0, 1.0);
        Self { path, prefs }
    }

    pub fn prefs(&self) -> ToolbarPrefs {
        self.prefs
    }

    /// Changes every window at once. The change stays in use even if it cannot be saved.
    pub fn save(&mut self, prefs: ToolbarPrefs, cx: &mut Context<Self>) -> io::Result<()> {
        if mem::replace(&mut self.prefs, prefs) == prefs {
            return Ok(());
        }
        cx.notify();
        self.write()
    }

    /// Writes beside the file and renames, so a crash leaves the old one.
    fn write(&self) -> io::Result<()> {
        let dir = self.path.parent().unwrap_or(Path::new("."));
        fs::create_dir_all(dir)?;
        let mut file = NamedTempFile::new_in(dir)?;
        file.write_all(&serde_json::to_vec_pretty(&self.prefs)?)?;
        file.as_file().sync_all()?;
        file.persist(&self.path)?;
        Ok(())
    }
}

/// The border closest to the pointer, and how far along it the pointer is. The pointer may be
/// outside the window, as it can be during a drag.
pub fn snap_to_border(
    pointer_x: f32,
    pointer_y: f32,
    win_w: f32,
    win_h: f32,
) -> (ToolbarEdge, f32) {
    let (mut edge, mut distance) = (ToolbarEdge::Top, pointer_y);
    for (other, to_other) in [
        (ToolbarEdge::Bottom, win_h - pointer_y),
        (ToolbarEdge::Left, pointer_x),
        (ToolbarEdge::Right, win_w - pointer_x),
    ] {
        if to_other < distance {
            (edge, distance) = (other, to_other);
        }
    }
    let position = if edge.is_vertical() {
        fraction(pointer_y, win_h)
    } else {
        fraction(pointer_x, win_w)
    };
    (edge, position)
}

/// `offset` as a toolbar position, where `length` is all the way.
pub fn fraction(offset: f32, length: f32) -> f32 {
    (offset / length.max(1.0)).clamp(DRAG_RANGE.0, DRAG_RANGE.1)
}

#[cfg(test)]
mod tests {
    use gpui::{AppContext, TestAppContext};

    use super::*;

    fn loaded(json: &str) -> ToolbarPrefs {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("toolbar_prefs.json"), json).unwrap();
        ToolbarPrefsStore::load(dir.path()).prefs()
    }

    #[gpui::test]
    fn preferences_survive_a_restart(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let dir = dir.path().join("new");
        let store = cx.new(|_| ToolbarPrefsStore::load(&dir));
        let prefs = ToolbarPrefs {
            edge: ToolbarEdge::Left,
            position: 0.25,
            collapsed_items: CollapsedItems {
                monitors: false,
                disconnect: true,
                ..Default::default()
            },
        };
        assert_ne!(store.read_with(cx, |store, _| store.prefs()), prefs);
        store.update(cx, |store, cx| store.save(prefs, cx).unwrap());
        assert_eq!(ToolbarPrefsStore::load(&dir).prefs(), prefs);
    }

    #[test]
    fn whatever_the_file_lacks_gets_its_default() {
        let default = ToolbarPrefs::default();
        for json in ["", "[1", "{}", r#"{"edge":"middle"}"#] {
            assert_eq!(loaded(json), default, "{json}");
        }
        let prefs = loaded(r#"{"edge":"right","collapsed_items":{"stats":false}}"#);
        let collapsed_items = CollapsedItems {
            stats: false,
            ..default.collapsed_items
        };
        let expected = ToolbarPrefs {
            edge: ToolbarEdge::Right,
            collapsed_items,
            ..default
        };
        assert_eq!(prefs, expected);
    }

    #[test]
    fn positions_outside_the_edge_are_clamped() {
        for (saved, position) in [("-3", 0.0), ("0.2", 0.2), ("7", 1.0)] {
            assert_eq!(
                loaded(&format!(r#"{{"position":{saved}}}"#)).position,
                position
            );
        }
    }

    #[test]
    fn the_closest_border_wins() {
        use ToolbarEdge::{Bottom, Left, Right, Top};
        for (x, y, expected) in [
            (500., 10., (Top, 0.5)),
            (250., 10., (Top, 0.25)),
            (750., 490., (Bottom, 0.75)),
            (10., 100., (Left, 0.2)),
            (990., 400., (Right, 0.8)),
            // In a corner the nearer side wins, and the toolbar stays off the very end.
            (4., 2., (Top, 0.05)),
            (2., 4., (Left, 0.05)),
            (996., 2., (Top, 0.95)),
            (998., 4., (Right, 0.05)),
            (4., 498., (Bottom, 0.05)),
            (2., 496., (Left, 0.95)),
            (996., 498., (Bottom, 0.95)),
            (998., 496., (Right, 0.95)),
            // Exactly in the corners.
            (0., 0., (Top, 0.05)),
            (1000., 500., (Bottom, 0.95)),
            // Outside the window.
            (500., -80., (Top, 0.5)),
            (1200., 250., (Right, 0.5)),
        ] {
            assert_eq!(snap_to_border(x, y, 1000., 500.), expected, "({x}, {y})");
        }
        // A window without a size has no positions to divide by.
        assert_eq!(snap_to_border(0., 0., 0., 0.), (Top, 0.05));
    }
}
