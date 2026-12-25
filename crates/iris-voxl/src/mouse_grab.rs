//! Tells when a game on this machine takes the mouse for itself.

use std::time::{Duration, Instant};

use iris_proto::protocol::DisplayInfo;

/// How long the mouse has to stay grabbed to count, so that brief flickers do nothing.
pub const GRAB_DWELL: Duration = Duration::from_millis(150);
/// How long it has to stay released to count. Short, so that leaving a game feels instant.
pub const RELEASE_DWELL: Duration = Duration::from_millis(80);

/// What the mouse cursor and the active window are like now. The default is not grabbed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GrabSample {
    pub cursor_visible: bool,
    /// The cursor can't reach all of the desktop.
    pub cursor_clipped: bool,
    /// The active window is full-screen, with or without borders.
    pub foreground_covers_display: bool,
}

impl Default for GrabSample {
    fn default() -> Self {
        Self {
            cursor_visible: true,
            cursor_clipped: false,
            foreground_covers_display: false,
        }
    }
}

/// A hidden cursor alone is not enough, because many programs hide it while the user types.
pub fn is_grabbed(sample: &GrabSample) -> bool {
    sample.cursor_clipped || (!sample.cursor_visible && sample.foreground_covers_display)
}

/// Whether the mouse is grabbed, without the short changes. Starts out released.
#[derive(Debug, Default)]
pub struct MouseGrabDetector {
    grabbed: bool,
    /// Since when the samples have said the opposite.
    pending: Option<Instant>,
}

impl MouseGrabDetector {
    /// Takes a new sample. Returns whether the mouse is grabbed now, if that changed.
    pub fn update(&mut self, sample: &GrabSample, now: Instant) -> Option<bool> {
        let seen = is_grabbed(sample);
        if seen == self.grabbed {
            self.pending = None;
            return None;
        }
        let since = *self.pending.get_or_insert(now);
        let dwell = if seen { GRAB_DWELL } else { RELEASE_DWELL };
        if now.duration_since(since) < dwell {
            return None;
        }
        self.pending = None;
        self.grabbed = seen;
        Some(seen)
    }
}

/// What the cursor and the active window are like now, given all `displays`.
pub fn sample_mouse_grab(displays: &[DisplayInfo]) -> GrabSample {
    platform::sample(displays)
}

#[cfg(target_os = "windows")]
mod platform {
    use super::{DisplayInfo, GrabSample};
    use crate::displays::PhysicalPixels;
    use windows::Win32::Foundation::RECT;
    use windows::Win32::UI::WindowsAndMessaging::{
        GetClipCursor, GetCursorInfo, GetForegroundWindow, GetSystemMetrics, GetWindowLongW,
        GetWindowRect, CURSORINFO, CURSOR_SHOWING, GWL_STYLE, SM_CXVIRTUALSCREEN,
        SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN, WS_CAPTION, WS_MAXIMIZE,
    };

    /// Whatever can't be read, as while the secure desktop is showing, counts as not grabbed.
    pub fn sample(displays: &[DisplayInfo]) -> GrabSample {
        let _dpi = PhysicalPixels::enter();
        GrabSample {
            cursor_visible: cursor_visible(),
            cursor_clipped: cursor_clipped(),
            foreground_covers_display: foreground()
                .is_some_and(|window| displays.iter().any(|d| covers(&window, d))),
        }
    }

    fn cursor_visible() -> bool {
        let mut info = CURSORINFO {
            cbSize: size_of::<CURSORINFO>() as u32,
            ..Default::default()
        };
        // Some games set no cursor image instead of hiding the cursor.
        unsafe { GetCursorInfo(&mut info) }.is_err()
            || (info.flags.0 & CURSOR_SHOWING.0 != 0 && !info.hCursor.is_invalid())
    }

    fn cursor_clipped() -> bool {
        let mut clip = RECT::default();
        if unsafe { GetClipCursor(&mut clip) }.is_err() {
            return false;
        }
        let desktop = unsafe {
            let (x, y) = (
                GetSystemMetrics(SM_XVIRTUALSCREEN),
                GetSystemMetrics(SM_YVIRTUALSCREEN),
            );
            RECT {
                left: x,
                top: y,
                right: x + GetSystemMetrics(SM_CXVIRTUALSCREEN),
                bottom: y + GetSystemMetrics(SM_CYVIRTUALSCREEN),
            }
        };
        confines(&clip, &desktop)
    }

    /// Whether `clip` keeps the cursor from a part of `desktop`.
    pub(super) fn confines(clip: &RECT, desktop: &RECT) -> bool {
        clip.left < clip.right
            && clip.top < clip.bottom
            && (clip.left > desktop.left
                || clip.top > desktop.top
                || clip.right < desktop.right
                || clip.bottom < desktop.bottom)
    }

    /// Where the active window is, unless it is an ordinary maximized one. Those leave only the
    /// taskbar free, which is less than 5% of many displays.
    fn foreground() -> Option<RECT> {
        unsafe {
            let window = GetForegroundWindow();
            let maximized = (WS_CAPTION | WS_MAXIMIZE).0;
            if GetWindowLongW(window, GWL_STYLE) as u32 & maximized == maximized {
                return None;
            }
            let mut area = RECT::default();
            GetWindowRect(window, &mut area).ok()?;
            Some(area)
        }
    }

    /// Whether `window` takes up at least 95% of `display`.
    pub(super) fn covers(window: &RECT, display: &DisplayInfo) -> bool {
        let overlap = |start: i32, end: i32, at: i32, size: u32| {
            let at = i64::from(at);
            (i64::from(end).min(at + i64::from(size)) - i64::from(start).max(at)).max(0)
        };
        let shared = overlap(window.left, window.right, display.x, display.width)
            * overlap(window.top, window.bottom, display.y, display.height);
        let all = i64::from(display.width) * i64::from(display.height);
        all > 0 && shared * 100 >= all * 95
    }
}

#[cfg(target_os = "macos")]
mod platform {
    use super::{DisplayInfo, GrabSample};

    #[link(name = "CoreGraphics", kind = "framework")]
    extern "C" {
        fn CGCursorIsVisible() -> u32;
    }

    // shortcut: any hidden cursor counts, look at the active window's size if typing triggers it.
    pub fn sample(_: &[DisplayInfo]) -> GrabSample {
        let cursor_visible = unsafe { CGCursorIsVisible() } != 0;
        GrabSample {
            cursor_visible,
            cursor_clipped: false,
            foreground_covers_display: !cursor_visible,
        }
    }
}

#[cfg(not(any(target_os = "windows", target_os = "macos")))]
mod platform {
    pub fn sample(_: &[super::DisplayInfo]) -> super::GrabSample {
        super::GrabSample::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const DESKTOP: GrabSample = GrabSample {
        cursor_visible: true,
        cursor_clipped: false,
        foreground_covers_display: false,
    };
    const TYPING: GrabSample = GrabSample {
        cursor_visible: false,
        ..DESKTOP
    };
    const FULLSCREEN_MENU: GrabSample = GrabSample {
        foreground_covers_display: true,
        ..DESKTOP
    };
    const FULLSCREEN_GAME: GrabSample = GrabSample {
        cursor_visible: false,
        ..FULLSCREEN_MENU
    };
    const CLIPPED: GrabSample = GrabSample {
        cursor_clipped: true,
        ..DESKTOP
    };

    /// A detector, and a clock that moves 10 ms with every sample.
    struct Sim(MouseGrabDetector, Instant);

    impl Sim {
        fn new() -> Self {
            Self(MouseGrabDetector::default(), Instant::now())
        }

        /// Repeats a sample for `ms`; returns the changes as (ms since the first one, grabbed).
        fn run(&mut self, sample: GrabSample, ms: u64) -> Vec<(u64, bool)> {
            (0..ms / 10)
                .filter_map(|i| {
                    self.1 += Duration::from_millis(10);
                    Some((i * 10, self.0.update(&sample, self.1)?))
                })
                .collect()
        }
    }

    #[test]
    fn a_full_screen_game_that_hides_the_cursor_grabs_after_150_ms() {
        let mut sim = Sim::new();
        assert_eq!(sim.run(FULLSCREEN_MENU, 1000), []);
        assert_eq!(sim.run(FULLSCREEN_GAME, 1000), [(150, true)]);
    }

    #[test]
    fn a_clipped_cursor_grabs_even_in_a_window() {
        assert_eq!(Sim::new().run(CLIPPED, 1000), [(150, true)]);
    }

    #[test]
    fn typing_with_a_hidden_cursor_does_not_grab() {
        assert_eq!(Sim::new().run(TYPING, 5000), []);
    }

    #[test]
    fn the_windows_key_or_a_menu_releases_after_80_ms() {
        for released in [DESKTOP, FULLSCREEN_MENU] {
            let mut sim = Sim::new();
            sim.run(FULLSCREEN_GAME, 1000);
            assert_eq!(sim.run(released, 1000), [(80, false)]);
            assert_eq!(sim.run(FULLSCREEN_GAME, 1000), [(150, true)]);
        }
    }

    #[test]
    fn flickers_do_nothing_and_do_not_add_up() {
        let mut sim = Sim::new();
        for _ in 0..10 {
            assert_eq!(sim.run(CLIPPED, 150), []);
            assert_eq!(sim.run(DESKTOP, 10), []);
        }
        sim.run(CLIPPED, 1000);
        for _ in 0..10 {
            assert_eq!(sim.run(DESKTOP, 80), []);
            assert_eq!(sim.run(CLIPPED, 10), []);
        }
    }

    #[cfg(target_os = "windows")]
    mod windows_geometry {
        use super::super::platform::{confines, covers};
        use iris_proto::protocol::DisplayInfo;
        use windows::Win32::Foundation::RECT;

        fn rect(left: i32, top: i32, right: i32, bottom: i32) -> RECT {
            RECT {
                left,
                top,
                right,
                bottom,
            }
        }

        #[test]
        fn only_a_part_of_the_desktop_confines() {
            let desktop = rect(-1920, 0, 1920, 1080);
            assert!(!confines(&desktop, &desktop));
            assert!(!confines(&rect(-9999, -9999, 9999, 9999), &desktop));
            assert!(!confines(&rect(0, 0, 0, 0), &desktop));
            assert!(confines(&rect(0, 0, 1920, 1080), &desktop));
            assert!(confines(&rect(-1920, 0, 1920, 1079), &desktop));
            // Some games hold the cursor on one pixel.
            assert!(confines(&rect(960, 540, 961, 541), &desktop));
        }

        #[test]
        fn covering_takes_95_percent_of_one_display() {
            let left = DisplayInfo {
                id: "left".into(),
                name: "Left".into(),
                x: -1920,
                y: 0,
                width: 1920,
                height: 1080,
                scale_factor: 1.0,
                is_primary: false,
            };
            assert!(covers(&rect(-1920, 0, 0, 1080), &left));
            assert!(covers(&rect(-1920, 0, 1920, 1080), &left));
            assert!(covers(&rect(-1920, 0, 0, 1026), &left));
            assert!(!covers(&rect(-1920, 0, 0, 1025), &left));
            assert!(!covers(&rect(0, 0, 1920, 1080), &left));
        }
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn a_window_cannot_cover_unknown_displays() {
        assert!(!sample_mouse_grab(&[]).foreground_covers_display);
    }
}
