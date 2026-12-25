//! Decides which display to stream when the stream follows the cursor or the active window.

use std::time::{Duration, Instant};

use iris_proto::protocol::{DisplayInfo, FollowMode};

/// How long the cursor or the active window has to stay on another display to count, so that
/// grazing the edge between two of them does nothing.
pub const DWELL: Duration = Duration::from_millis(120);

/// The displays that have the cursor and the active window. `None` where that is unknown.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FocusSample {
    pub cursor_display: Option<String>,
    pub active_window_display: Option<String>,
}

/// Where the cursor or the active window is, without the short visits.
#[derive(Debug, Default)]
struct Tracker {
    settled_display_id: Option<String>,
    /// Where it has been since the given time, if that is somewhere else.
    pending: Option<(String, Instant)>,
}

impl Tracker {
    /// Returns the display it has just settled on, if that changed.
    fn update(&mut self, seen: &Option<String>, now: Instant) -> Option<String> {
        let seen = seen.as_ref().filter(|_| *seen != self.settled_display_id);
        let Some(seen) = seen else {
            self.pending = None;
            return None;
        };
        match &self.pending {
            Some((id, since)) if id == seen => {
                if now.duration_since(*since) < DWELL {
                    return None;
                }
            }
            _ => {
                self.pending = Some((seen.clone(), now));
                return None;
            }
        }
        self.settle(seen);
        Some(seen.clone())
    }

    fn settle(&mut self, id: &str) {
        self.pending = None;
        self.settled_display_id = Some(id.into());
    }
}

/// Moves the stream only when what it follows moves, so a display that was selected by hand
/// stays until then.
#[derive(Debug)]
pub struct FollowController {
    mode: FollowMode,
    current_display_id: Option<String>,
    cursor: Tracker,
    window: Tracker,
}

impl Default for FollowController {
    fn default() -> Self {
        Self {
            mode: FollowMode::Off,
            current_display_id: None,
            cursor: Tracker::default(),
            window: Tracker::default(),
        }
    }
}

impl FollowController {
    pub fn mode(&self) -> FollowMode {
        self.mode
    }

    /// Follows in another way, starting with where that points now.
    pub fn set_mode(&mut self, mode: FollowMode) {
        self.mode = mode;
        self.cursor = Tracker::default();
        self.window = Tracker::default();
    }

    /// Tells which display is streamed, whatever changed it.
    pub fn set_current(&mut self, display_id: Option<String>) {
        self.current_display_id = display_id;
    }

    /// Takes where things are now for granted. A display that the user picks right after this
    /// stays until the cursor or the active window moves on from `sample`.
    pub fn settle(&mut self, sample: &FocusSample) {
        for (tracker, seen) in [
            (&mut self.cursor, &sample.cursor_display),
            (&mut self.window, &sample.active_window_display),
        ] {
            if let Some(seen) = seen {
                tracker.settle(seen);
            }
        }
    }

    /// Takes a new sample. Returns the display to switch to, if any.
    pub fn update(&mut self, sample: &FocusSample, now: Instant) -> Option<String> {
        let mut target = None;
        if matches!(self.mode, FollowMode::Cursor | FollowMode::Both) {
            target = self.cursor.update(&sample.cursor_display, now);
        }
        if matches!(self.mode, FollowMode::ActiveWindow | FollowMode::Both) {
            // The window wins if both settle at once.
            let window = self.window.update(&sample.active_window_display, now);
            target = window.or(target);
        }
        let target = target.filter(|id| Some(id) != self.current_display_id.as_ref())?;
        self.current_display_id = Some(target.clone());
        Some(target)
    }
}

/// Where the cursor and the active window are now, among `displays`.
pub fn sample_focus_displays(displays: &[DisplayInfo]) -> FocusSample {
    platform::sample(displays)
}

#[cfg(target_os = "macos")]
pub(crate) use platform::cursor;

#[cfg(target_os = "windows")]
mod platform {
    use super::{DisplayInfo, FocusSample};
    use crate::displays::{monitor_id, PhysicalPixels};
    use windows::Win32::Foundation::POINT;
    use windows::Win32::Graphics::Gdi::{
        MonitorFromPoint, MonitorFromWindow, HMONITOR, MONITOR_DEFAULTTONULL,
    };
    use windows::Win32::UI::WindowsAndMessaging::{GetCursorPos, GetForegroundWindow};

    pub fn sample(displays: &[DisplayInfo]) -> FocusSample {
        let _dpi = PhysicalPixels::enter();
        let find = |monitor: HMONITOR| {
            monitor_id(monitor).filter(|id| displays.iter().any(|d| d.id == *id))
        };
        unsafe {
            let mut at = POINT::default();
            // Fails while the secure desktop is showing.
            let cursor = GetCursorPos(&mut at).is_ok();
            FocusSample {
                cursor_display: cursor
                    .then(|| MonitorFromPoint(at, MONITOR_DEFAULTTONULL))
                    .and_then(find),
                active_window_display: find(MonitorFromWindow(
                    GetForegroundWindow(),
                    MONITOR_DEFAULTTONULL,
                )),
            }
        }
    }
}

#[cfg(target_os = "macos")]
mod platform {
    use super::{DisplayInfo, FocusSample};
    use crate::mac::capture::dict_i64;
    use crate::mac::ffi::*;

    pub fn sample(displays: &[DisplayInfo]) -> FocusSample {
        let find = |point: Option<CGPoint>| {
            let (mut id, mut count) = (0, 0);
            let status = unsafe { CGGetDisplaysWithPoint(point?, 1, &mut id, &mut count) };
            let id = (status == 0 && count > 0).then(|| id.to_string())?;
            displays.iter().any(|d| d.id == id).then_some(id)
        };
        FocusSample {
            cursor_display: find(cursor()),
            active_window_display: find(active_window_centre()),
        }
    }

    pub(crate) fn cursor() -> Option<CGPoint> {
        unsafe {
            let event = CGEventCreate(std::ptr::null_mut());
            if event.is_null() {
                return None;
            }
            let at = CGEventGetLocation(event);
            CFRelease(event);
            Some(at)
        }
    }

    /// The list is in front-to-back order, so its first ordinary window is the active one. This
    /// works from any thread, unlike asking AppKit for the active application.
    fn active_window_centre() -> Option<CGPoint> {
        unsafe {
            let options = kCGWindowListOptionOnScreenOnly | kCGWindowListExcludeDesktopElements;
            let windows = CGWindowListCopyWindowInfo(options, 0);
            if windows.is_null() {
                return None;
            }
            // Menus, the Dock and the like are on other layers.
            let bounds = (0..CFArrayGetCount(windows))
                .map(|i| CFArrayGetValueAtIndex(windows, i))
                .find(|&w| dict_i64(w, kCGWindowLayer) == Some(0))
                .and_then(|w| {
                    let bounds = CFDictionaryGetValue(w, kCGWindowBounds);
                    let mut r = CGRect::default();
                    let ok =
                        !bounds.is_null() && CGRectMakeWithDictionaryRepresentation(bounds, &mut r);
                    ok.then_some(r)
                });
            CFRelease(windows);
            bounds.map(|r| CGPoint {
                x: r.origin.x + r.size.width / 2.0,
                y: r.origin.y + r.size.height / 2.0,
            })
        }
    }
}

#[cfg(not(any(target_os = "windows", target_os = "macos")))]
mod platform {
    pub fn sample(_: &[super::DisplayInfo]) -> super::FocusSample {
        super::FocusSample::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A controller, and a clock that moves 40 ms with every sample.
    struct Sim(FollowController, Instant);

    impl Sim {
        /// Streaming `a`, which also has the cursor and the active window.
        fn new(mode: FollowMode) -> Self {
            let mut sim = Self(FollowController::default(), Instant::now());
            sim.0.set_current(Some("a".into()));
            sim.0.set_mode(mode);
            assert_eq!(sim.run("a", "a", 5), []);
            sim
        }

        /// Repeats a sample; returns the switches as (sample number, display).
        fn run(&mut self, cursor: &str, window: &str, samples: usize) -> Vec<(usize, String)> {
            let id = |id: &str| (!id.is_empty()).then(|| id.to_string());
            let sample = FocusSample {
                cursor_display: id(cursor),
                active_window_display: id(window),
            };
            (0..samples)
                .filter_map(|i| {
                    self.1 += Duration::from_millis(40);
                    Some((i, self.0.update(&sample, self.1)?))
                })
                .collect()
        }
    }

    /// The sample at which a change that began with sample 0 has lasted for [`DWELL`].
    const SETTLED: usize = 3;

    fn to(id: &str) -> Vec<(usize, String)> {
        vec![(SETTLED, id.into())]
    }

    #[test]
    fn switches_once_after_the_dwell() {
        let mut sim = Sim::new(FollowMode::Cursor);
        assert_eq!(sim.run("b", "a", 10), to("b"));
        assert_eq!(sim.run("a", "a", 10), to("a"));
    }

    #[test]
    fn grazing_a_border_does_nothing() {
        let mut sim = Sim::new(FollowMode::Cursor);
        for _ in 0..10 {
            assert_eq!(sim.run("b", "a", SETTLED), []);
            assert_eq!(sim.run("a", "a", 1), []);
        }
        // Passing through a display on the way to another restarts the wait.
        assert_eq!(sim.run("b", "a", SETTLED), []);
        assert_eq!(sim.run("c", "a", 10), to("c"));
        // So does losing sight of the cursor.
        assert_eq!(sim.run("a", "a", SETTLED), []);
        assert_eq!(sim.run("", "a", 1), []);
        assert_eq!(sim.run("a", "a", 10), to("a"));
    }

    #[test]
    fn each_mode_follows_only_what_it_says() {
        assert_eq!(Sim::new(FollowMode::Off).run("b", "b", 10), []);
        assert_eq!(Sim::new(FollowMode::Cursor).run("a", "b", 10), []);
        assert_eq!(Sim::new(FollowMode::ActiveWindow).run("b", "a", 10), []);
        assert_eq!(
            Sim::new(FollowMode::ActiveWindow).run("a", "b", 10),
            to("b")
        );
    }

    #[test]
    fn both_follows_whichever_changed_last() {
        let mut sim = Sim::new(FollowMode::Both);
        assert_eq!(sim.run("b", "a", 10), to("b"));
        assert_eq!(sim.run("b", "c", 10), to("c"));
        assert_eq!(sim.run("a", "c", 10), to("a"));
        // Already there.
        assert_eq!(sim.run("a", "a", 10), []);
        // The window wins a tie.
        assert_eq!(sim.run("b", "c", 10), to("c"));
    }

    #[test]
    fn a_new_mode_starts_where_it_points() {
        let mut sim = Sim::new(FollowMode::Off);
        sim.run("b", "c", 10);
        sim.0.set_mode(FollowMode::Cursor);
        assert_eq!(sim.run("b", "c", 10), to("b"));
        sim.0.set_mode(FollowMode::ActiveWindow);
        assert_eq!(sim.run("b", "c", 10), to("c"));
        sim.0.set_mode(FollowMode::Off);
        assert_eq!(sim.run("a", "a", 10), []);
    }

    #[test]
    fn a_selected_display_stays_until_something_moves() {
        let mut sim = Sim::new(FollowMode::Cursor);
        let now = FocusSample {
            cursor_display: Some("b".into()),
            active_window_display: None,
        };
        // Selected while the cursor was about to take the stream to `b`.
        assert_eq!(sim.run("b", "a", 2), []);
        sim.0.settle(&now);
        sim.0.set_current(Some("c".into()));
        assert_eq!(sim.run("b", "a", 10), []);
        assert_eq!(sim.run("a", "a", 10), to("a"));

        // Selected right after the mode, before the first sample.
        sim.0.set_mode(FollowMode::Cursor);
        sim.0.settle(&now);
        assert_eq!(sim.run("b", "a", 10), []);
    }

    #[cfg(any(target_os = "windows", target_os = "macos"))]
    #[test]
    fn samples_only_known_displays() {
        let displays = crate::displays::list_displays().unwrap();
        let sample = sample_focus_displays(&displays);
        println!("{sample:?}");
        for id in [&sample.cursor_display, &sample.active_window_display] {
            assert!(id.iter().all(|id| displays.iter().any(|d| d.id == *id)));
        }
        assert_eq!(sample_focus_displays(&[]), FocusSample::default());
    }
}
