//! Detection of the local escape chord.

use std::collections::HashSet;
use std::time::{Duration, Instant};

use iris_proto::hid::HidUsage;

/// Longest gap between the two presses of a double tap.
const DOUBLE_TAP_WINDOW: Duration = Duration::from_millis(400);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DoubleTap {
    RightAlt,
    RightMeta,
}

/// The keys that hand input back to the local machine. `alt` is Option on macOS and
/// `meta` is Cmd or Win; either side counts.
///
/// Extra held keys do not block the chord, so a key whose release was missed can never
/// disable it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EscapeChord {
    pub ctrl: bool,
    pub alt: bool,
    pub shift: bool,
    pub meta: bool,
    pub key: HidUsage,
    /// Second way out, on top of the chord.
    pub double_tap: Option<DoubleTap>,
}

impl Default for EscapeChord {
    /// Ctrl + Alt + Shift + G.
    fn default() -> Self {
        Self {
            ctrl: true,
            alt: true,
            shift: true,
            meta: false,
            key: HidUsage::G,
            double_tap: None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyOutcome {
    Forward,
    /// This press completed the escape chord and must not be forwarded.
    Escape,
}

/// Tracks held keys and spots the escape chord. It reads no clock and calls no OS API.
#[derive(Debug)]
pub struct ChordTracker {
    chord: EscapeChord,
    held: HashSet<HidUsage>,
    /// When the double-tap key was last pressed, if no other key was pressed since.
    last_tap: Option<Instant>,
}

impl ChordTracker {
    pub fn new(chord: EscapeChord) -> Self {
        Self {
            chord,
            held: HashSet::new(),
            last_tap: None,
        }
    }

    pub fn is_held(&self, usage: HidUsage) -> bool {
        self.held.contains(&usage)
    }

    pub fn key(&mut self, usage: HidUsage, down: bool, now: Instant) -> KeyOutcome {
        if !down {
            self.held.remove(&usage);
            return KeyOutcome::Forward;
        }
        let fresh = self.held.insert(usage);
        let double_tapped = fresh && self.double_tapped(usage, now);
        if double_tapped || self.chord_pressed(usage) {
            KeyOutcome::Escape
        } else {
            KeyOutcome::Forward
        }
    }

    /// Forgets every held key and returns them.
    pub fn release_all(&mut self) -> HashSet<HidUsage> {
        self.last_tap = None;
        std::mem::take(&mut self.held)
    }

    fn chord_pressed(&self, usage: HidUsage) -> bool {
        let held = |wanted: bool, left, right| !wanted || self.is_held(left) || self.is_held(right);
        usage == self.chord.key
            && held(self.chord.ctrl, HidUsage::LEFT_CTRL, HidUsage::RIGHT_CTRL)
            && held(self.chord.alt, HidUsage::LEFT_ALT, HidUsage::RIGHT_ALT)
            && held(
                self.chord.shift,
                HidUsage::LEFT_SHIFT,
                HidUsage::RIGHT_SHIFT,
            )
            && held(self.chord.meta, HidUsage::LEFT_META, HidUsage::RIGHT_META)
    }

    fn double_tapped(&mut self, usage: HidUsage, now: Instant) -> bool {
        let tap_key = self.chord.double_tap.map(|tap| match tap {
            DoubleTap::RightAlt => HidUsage::RIGHT_ALT,
            DoubleTap::RightMeta => HidUsage::RIGHT_META,
        });
        if tap_key != Some(usage) {
            self.last_tap = None;
            return false;
        }
        self.last_tap
            .replace(now)
            .is_some_and(|last| now.duration_since(last) <= DOUBLE_TAP_WINDOW)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn press(tracker: &mut ChordTracker, keys: &[HidUsage]) -> Vec<KeyOutcome> {
        let now = Instant::now();
        keys.iter().map(|&k| tracker.key(k, true, now)).collect()
    }

    #[test]
    fn default_chord_accepts_either_side_and_extra_keys() {
        for keys in [
            [
                HidUsage::LEFT_CTRL,
                HidUsage::LEFT_ALT,
                HidUsage::LEFT_SHIFT,
            ],
            [
                HidUsage::RIGHT_SHIFT,
                HidUsage::RIGHT_ALT,
                HidUsage::RIGHT_CTRL,
            ],
        ] {
            let mut tracker = ChordTracker::new(EscapeChord::default());
            assert_eq!(press(&mut tracker, &[HidUsage::W]), [KeyOutcome::Forward]);
            assert_eq!(press(&mut tracker, &keys), [KeyOutcome::Forward; 3]);
            assert_eq!(press(&mut tracker, &[HidUsage::G]), [KeyOutcome::Escape]);
        }
    }

    #[test]
    fn partial_chord_neither_triggers_nor_sticks() {
        let mut tracker = ChordTracker::new(EscapeChord::default());
        let now = Instant::now();
        press(&mut tracker, &[HidUsage::LEFT_CTRL, HidUsage::LEFT_ALT]);
        assert_eq!(press(&mut tracker, &[HidUsage::G]), [KeyOutcome::Forward]);
        for key in [HidUsage::G, HidUsage::LEFT_CTRL] {
            tracker.key(key, false, now);
        }
        // Ctrl is up again, so completing the rest must not count.
        assert_eq!(
            press(&mut tracker, &[HidUsage::LEFT_SHIFT, HidUsage::G]),
            [KeyOutcome::Forward; 2]
        );
        assert!(!tracker.is_held(HidUsage::LEFT_CTRL));
    }

    #[test]
    fn custom_chord_replaces_the_default() {
        let mut tracker = ChordTracker::new(EscapeChord {
            ctrl: false,
            alt: false,
            shift: false,
            meta: true,
            key: HidUsage::F12,
            double_tap: None,
        });
        assert_eq!(
            press(&mut tracker, &[HidUsage::RIGHT_META, HidUsage::F12]),
            [KeyOutcome::Forward, KeyOutcome::Escape]
        );
    }

    #[test]
    fn double_tap_needs_two_quick_uninterrupted_presses() {
        let ms = Duration::from_millis;
        let start = Instant::now();
        // (key pressed in between, gap between the presses, expected second outcome)
        for (between, gap, expected) in [
            (None, ms(200), KeyOutcome::Escape),
            (None, ms(600), KeyOutcome::Forward),
            (Some(HidUsage::Q), ms(200), KeyOutcome::Forward),
        ] {
            let mut tracker = ChordTracker::new(EscapeChord {
                double_tap: Some(DoubleTap::RightAlt),
                ..EscapeChord::default()
            });
            let tap = HidUsage::RIGHT_ALT;
            assert_eq!(tracker.key(tap, true, start), KeyOutcome::Forward);
            // Autorepeat while held is not a second tap.
            assert_eq!(tracker.key(tap, true, start + ms(50)), KeyOutcome::Forward);
            tracker.key(tap, false, start + ms(60));
            if let Some(key) = between {
                tracker.key(key, true, start + ms(70));
            }
            assert_eq!(tracker.key(tap, true, start + gap), expected);
        }
    }
}
