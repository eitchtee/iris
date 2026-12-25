//! Platform-independent capture rules: what to forward, what to hide from the local OS.

use std::collections::HashSet;
use std::sync::mpsc::Sender;
use std::time::{Duration, Instant};

use iris_proto::hid::HidUsage;

use crate::chord::{ChordTracker, EscapeChord, KeyOutcome};
use crate::{CaptureMode, CapturedEvent};

/// Longer than the slowest autorepeat delay Windows offers (1 s).
const DRAIN_TIMEOUT: Duration = Duration::from_millis(1500);

/// What the local OS gets to see of an event.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Verdict {
    Suppress,
    Pass,
}

pub(crate) struct CaptureState {
    mode: CaptureMode,
    focused: bool,
    tracker: ChordTracker,
    buttons: HashSet<u8>,
    /// Keys still physically down from a capture that ended. They stay hidden until released,
    /// so holding the escape chord does not type "g" into the local window.
    drain: HashSet<HidUsage>,
    drain_until: Instant,
    events: Sender<CapturedEvent>,
}

impl CaptureState {
    pub fn new(chord: EscapeChord, events: Sender<CapturedEvent>) -> Self {
        Self {
            mode: CaptureMode::Disabled,
            focused: false,
            tracker: ChordTracker::new(chord),
            buttons: HashSet::new(),
            drain: HashSet::new(),
            drain_until: Instant::now(),
            events,
        }
    }

    pub fn mode(&self) -> CaptureMode {
        self.mode
    }

    pub fn capturing(&self) -> bool {
        self.focused && self.mode != CaptureMode::Disabled
    }

    pub fn pointer_locked(&self) -> bool {
        self.focused && self.mode == CaptureMode::GameMode
    }

    pub fn needs_keyboard(&self, now: Instant) -> bool {
        self.capturing() || (!self.drain.is_empty() && now < self.drain_until)
    }

    pub fn set_mode(&mut self, mode: CaptureMode, now: Instant) {
        self.transition(mode, self.focused, now);
    }

    pub fn set_focused(&mut self, focused: bool, now: Instant) {
        if self.capturing() && !focused {
            self.emit(CapturedEvent::FocusLost);
        }
        self.transition(self.mode, focused, now);
    }

    fn transition(&mut self, mode: CaptureMode, focused: bool, now: Instant) {
        let (was_capturing, was_locked) = (self.capturing(), self.pointer_locked());
        self.mode = mode;
        self.focused = focused;
        if (was_capturing && !self.capturing()) || (was_locked && !self.pointer_locked()) {
            self.drain.extend(self.tracker.release_all());
            self.drain_until = now + DRAIN_TIMEOUT;
            self.buttons.clear();
            self.emit(CapturedEvent::ReleaseAllKeys);
        }
    }

    /// `usage` is `None` for keys without a HID mapping: hidden while capturing, never
    /// forwarded. `already_down` says the local OS saw this key go down before capture began;
    /// such a key stays local until released, or the OS would think it is stuck.
    pub fn key(
        &mut self,
        usage: Option<HidUsage>,
        down: bool,
        already_down: bool,
        now: Instant,
    ) -> Verdict {
        if now >= self.drain_until {
            self.drain.clear();
        }
        if let Some(usage) = usage.filter(|usage| self.drain.contains(usage)) {
            if down {
                self.drain_until = now + DRAIN_TIMEOUT;
            } else {
                self.drain.remove(&usage);
            }
            return Verdict::Suppress;
        }
        if !self.capturing() {
            return Verdict::Pass;
        }
        let held = usage.is_some_and(|usage| self.tracker.is_held(usage));
        if !held && (!down || already_down) {
            return Verdict::Pass;
        }
        if let Some(hid_usage) = usage {
            match self.tracker.key(hid_usage, down, now) {
                KeyOutcome::Forward => self.emit(CapturedEvent::RawKey { hid_usage, down }),
                KeyOutcome::Escape => {
                    self.emit(CapturedEvent::EscapeChordTriggered);
                    self.set_mode(CaptureMode::Disabled, now);
                }
            }
        }
        Verdict::Suppress
    }

    /// Mouse input, forwarded only while the pointer is locked.
    pub fn mouse(&mut self, event: CapturedEvent) -> Verdict {
        if !self.pointer_locked() {
            return Verdict::Pass;
        }
        if let CapturedEvent::MouseButton { button, down } = event {
            if down {
                self.buttons.insert(button);
            } else if !self.buttons.remove(&button) {
                // Pressed before the lock, so the release belongs to the local OS.
                return Verdict::Pass;
            }
        }
        self.emit(event);
        Verdict::Suppress
    }

    fn emit(&mut self, event: CapturedEvent) {
        if self.events.send(event).is_err() {
            // The callback panicked. Nobody is listening, so give the input back.
            self.mode = CaptureMode::Disabled;
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc::{channel, Receiver};

    use super::*;
    use CapturedEvent::{EscapeChordTriggered, FocusLost, ReleaseAllKeys};
    use Verdict::{Pass, Suppress};

    struct Fixture {
        state: CaptureState,
        events: Receiver<CapturedEvent>,
        now: Instant,
    }

    impl Fixture {
        fn new(mode: CaptureMode) -> Self {
            let (tx, events) = channel();
            let mut state = CaptureState::new(EscapeChord::default(), tx);
            let now = Instant::now();
            state.set_focused(true, now);
            state.set_mode(mode, now);
            Self { state, events, now }
        }

        fn key(&mut self, usage: HidUsage, down: bool) -> Verdict {
            self.state.key(Some(usage), down, false, self.now)
        }

        fn events(&self) -> Vec<CapturedEvent> {
            self.events.try_iter().collect()
        }
    }

    fn raw(hid_usage: HidUsage, down: bool) -> CapturedEvent {
        CapturedEvent::RawKey { hid_usage, down }
    }

    const CHORD_MODIFIERS: [HidUsage; 3] = [
        HidUsage::LEFT_CTRL,
        HidUsage::LEFT_ALT,
        HidUsage::LEFT_SHIFT,
    ];

    #[test]
    fn escape_chord_releases_everything_and_stays_hidden_until_keys_are_up() {
        let mut f = Fixture::new(CaptureMode::GameMode);
        for key in CHORD_MODIFIERS {
            f.key(key, true);
        }
        f.events();

        assert_eq!(f.key(HidUsage::G, true), Suppress);
        assert_eq!(f.events(), [EscapeChordTriggered, ReleaseAllKeys]);
        assert_eq!(f.state.mode(), CaptureMode::Disabled);
        assert!(!f.state.pointer_locked());

        // Autorepeat of the held trigger key must reach neither side.
        assert_eq!(f.key(HidUsage::G, true), Suppress);
        assert_eq!(f.key(HidUsage::A, true), Pass);
        assert!(f.state.needs_keyboard(f.now));
        for key in CHORD_MODIFIERS.into_iter().chain([HidUsage::G]) {
            assert_eq!(f.key(key, false), Suppress);
        }
        assert!(!f.state.needs_keyboard(f.now));
        assert_eq!(f.key(HidUsage::G, true), Pass);
        assert_eq!(f.events(), []);
    }

    #[test]
    fn a_missed_release_does_not_swallow_a_later_press() {
        let mut f = Fixture::new(CaptureMode::HotkeysOnly);
        f.key(HidUsage::L, true);
        f.state.set_focused(false, f.now);
        f.now += Duration::from_secs(2);
        assert!(!f.state.needs_keyboard(f.now));
        assert_eq!(f.key(HidUsage::L, true), Pass);
    }

    #[test]
    fn hotkeys_are_forwarded_in_order_and_hidden_locally() {
        let mut f = Fixture::new(CaptureMode::HotkeysOnly);
        let keys = [
            (HidUsage::LEFT_META, true),
            (HidUsage::TAB, true),
            (HidUsage::TAB, false),
            (HidUsage::LEFT_META, false),
        ];
        for (key, down) in keys {
            assert_eq!(f.key(key, down), Suppress);
        }
        assert_eq!(f.events(), keys.map(|(key, down)| raw(key, down)));
    }

    #[test]
    fn focus_loss_releases_keys_and_focus_gain_resumes() {
        let mut f = Fixture::new(CaptureMode::GameMode);
        f.key(HidUsage::W, true);
        f.events();
        f.state.set_focused(false, f.now);
        assert_eq!(f.events(), [FocusLost, ReleaseAllKeys]);
        assert!(!f.state.capturing());
        assert_eq!(f.key(HidUsage::A, true), Pass);

        f.state.set_focused(true, f.now);
        assert!(f.state.pointer_locked());
        // W is still down from before; it needs a new press to count.
        f.key(HidUsage::W, true);
        f.key(HidUsage::W, false);
        assert_eq!(f.events(), []);
        f.key(HidUsage::W, true);
        assert_eq!(f.events(), [raw(HidUsage::W, true)]);
    }

    #[test]
    fn mode_transitions() {
        let mut f = Fixture::new(CaptureMode::Disabled);
        assert!(!f.state.capturing());
        // (mode, capturing, pointer locked, events)
        for (mode, capturing, locked, events) in [
            (CaptureMode::HotkeysOnly, true, false, vec![]),
            (CaptureMode::GameMode, true, true, vec![]),
            (CaptureMode::GameMode, true, true, vec![]),
            (CaptureMode::HotkeysOnly, true, false, vec![ReleaseAllKeys]),
            (CaptureMode::Disabled, false, false, vec![ReleaseAllKeys]),
            (CaptureMode::Disabled, false, false, vec![]),
        ] {
            f.state.set_mode(mode, f.now);
            assert_eq!(f.state.capturing(), capturing, "{mode:?}");
            assert_eq!(f.state.pointer_locked(), locked, "{mode:?}");
            assert_eq!(f.events(), events, "{mode:?}");
        }
    }

    #[test]
    fn input_pressed_before_capture_stays_local() {
        let mut f = Fixture::new(CaptureMode::GameMode);
        assert_eq!(
            f.state.key(Some(HidUsage::LEFT_CTRL), true, true, f.now),
            Pass
        );
        assert_eq!(f.key(HidUsage::LEFT_CTRL, false), Pass);
        let up = CapturedEvent::MouseButton {
            button: 1,
            down: false,
        };
        assert_eq!(f.state.mouse(up), Pass);
        assert_eq!(f.events(), []);
    }

    #[test]
    fn unmapped_keys_are_hidden_but_not_forwarded() {
        let mut f = Fixture::new(CaptureMode::HotkeysOnly);
        assert_eq!(f.state.key(None, true, false, f.now), Suppress);
        assert_eq!(f.events(), []);
    }

    #[test]
    fn mouse_is_forwarded_only_in_game_mode() {
        let delta = CapturedEvent::RawMouseDelta { dx: -3, dy: 7 };
        let mut f = Fixture::new(CaptureMode::HotkeysOnly);
        assert_eq!(f.state.mouse(delta), Pass);
        f.state.set_mode(CaptureMode::GameMode, f.now);
        assert_eq!(f.state.mouse(delta), Suppress);
        assert_eq!(f.events(), [delta]);
    }

    #[test]
    fn a_dead_callback_ends_capture() {
        let mut f = Fixture::new(CaptureMode::GameMode);
        f.events = channel().1;
        f.key(HidUsage::A, true);
        assert!(!f.state.capturing());
        assert_eq!(f.key(HidUsage::B, true), Pass);
    }
}
