//! Turns GPUI key events into protocol input for desktop mode.

use std::collections::HashMap;

use gpui::{Keystroke, Modifiers};
use iris_proto::protocol::InputEvent;

const SHIFT_L: u32 = 0xFFE1;
const CONTROL_L: u32 = 0xFFE3;
const ALT_L: u32 = 0xFFE9;
const SUPER_L: u32 = 0xFFEB;

/// Remembers what is held on the host, so every press gets the matching release.
#[derive(Default)]
pub struct KeyForwarder {
    /// Sends Ctrl as Super (Cmd or Win), and the other way round. Change it only while nothing is
    /// held on the host.
    pub swap_ctrl_cmd: bool,
    /// The physical ones.
    modifiers: Modifiers,
    /// GPUI key name to the keysym sent for its press. The name of a key can stay the same while
    /// its symbol changes with the modifiers.
    held: HashMap<String, u32>,
}

impl KeyForwarder {
    /// `None` leaves the key to the text input system, which handles layouts, dead keys and IMEs.
    /// Modifiers held since before the screen had the focus come first.
    pub fn key_down(&mut self, keystroke: &Keystroke) -> Option<Vec<InputEvent>> {
        let modifiers = &keystroke.modifiers;
        let shortcut = modifiers.control || modifiers.alt || modifiers.platform;
        let keysym = match named_keysym(&keystroke.key) {
            Some(keysym) => keysym,
            None if shortcut => char_keysym(single_char(&keystroke.key)?),
            None => return None,
        };
        // GPUI leaves Shift out where it is part of the symbol.
        let shift = modifiers.shift || self.modifiers.shift;
        let mut events = self.modifiers_changed(Modifiers {
            shift,
            ..*modifiers
        });
        self.held.insert(keystroke.key.clone(), keysym);
        events.push(InputEvent::KeySym { keysym, down: true });
        Some(events)
    }

    pub fn key_up(&mut self, keystroke: &Keystroke) -> Option<InputEvent> {
        let keysym = self.held.remove(&keystroke.key)?;
        Some(InputEvent::KeySym {
            keysym,
            down: false,
        })
    }

    pub fn modifiers_changed(&mut self, now: Modifiers) -> Vec<InputEvent> {
        let before = std::mem::replace(&mut self.modifiers, now);
        let mut events = Vec::new();
        if before.shift != now.shift {
            // GPUI names the release of such a key after its new symbol, `1` after `!`.
            self.held.retain(|key, keysym| {
                let symbol = single_char(key).is_some();
                if symbol {
                    events.push(InputEvent::KeySym {
                        keysym: *keysym,
                        down: false,
                    });
                }
                !symbol
            });
        }
        let (control, platform) = if self.swap_ctrl_cmd {
            (SUPER_L, CONTROL_L)
        } else {
            (CONTROL_L, SUPER_L)
        };
        let changed = [
            (before.control, now.control, control),
            (before.alt, now.alt, ALT_L),
            (before.shift, now.shift, SHIFT_L),
            (before.platform, now.platform, platform),
        ]
        .into_iter()
        .filter(|(before, now, _)| before != now)
        .map(|(_, down, keysym)| InputEvent::KeySym { keysym, down });
        events.extend(changed);
        events
    }

    /// Forgets everything held; the caller sends `ReleaseAllKeys`.
    pub fn reset(&mut self) {
        *self = Self {
            swap_ctrl_cmd: self.swap_ctrl_cmd,
            ..Self::default()
        };
    }
}

fn single_char(key: &str) -> Option<char> {
    let mut chars = key.chars();
    chars.next().filter(|_| chars.next().is_none())
}

fn char_keysym(c: char) -> u32 {
    match u32::from(c) {
        latin1 @ (0x20..=0x7E | 0xA0..=0xFF) => latin1,
        unicode => 0x0100_0000 | unicode,
    }
}

fn named_keysym(key: &str) -> Option<u32> {
    Some(match key {
        "space" => 0x20,
        "backspace" => 0xFF08,
        "tab" => 0xFF09,
        "enter" => 0xFF0D,
        "escape" => 0xFF1B,
        "home" => 0xFF50,
        "left" => 0xFF51,
        "up" => 0xFF52,
        "right" => 0xFF53,
        "down" => 0xFF54,
        "pageup" => 0xFF55,
        "pagedown" => 0xFF56,
        "end" => 0xFF57,
        "insert" => 0xFF63,
        "menu" => 0xFF67,
        "delete" => 0xFFFF,
        _ => {
            let number: u32 = key.strip_prefix('f')?.parse().ok()?;
            (1..=24).contains(&number).then(|| 0xFFBD + number)?
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stroke(source: &'static str) -> Keystroke {
        Keystroke::parse(source).unwrap()
    }

    fn sym(keysym: u32, down: bool) -> Option<InputEvent> {
        Some(InputEvent::KeySym { keysym, down })
    }

    /// A press while GPUI has told of its modifiers, as it does when they change.
    fn press(keys: &mut KeyForwarder, source: &'static str) -> Option<InputEvent> {
        let stroke = stroke(source);
        keys.modifiers_changed(stroke.modifiers);
        let mut events = keys.key_down(&stroke)?;
        assert_eq!(events.len(), 1);
        events.pop()
    }

    #[test]
    fn typing_is_text_and_the_rest_is_keysyms() {
        let mut keys = KeyForwarder::default();
        assert_eq!(keys.key_down(&stroke("a")), None);
        assert_eq!(keys.key_down(&stroke("f")), None);
        assert_eq!(keys.key_up(&stroke("a")), None);
        assert_eq!(press(&mut keys, "ctrl-c"), sym(0x63, true));
        assert_eq!(press(&mut keys, "enter"), sym(0xFF0D, true));
        assert_eq!(press(&mut keys, "f1"), sym(0xFFBE, true));
        assert_eq!(press(&mut keys, "f12"), sym(0xFFC9, true));
        assert_eq!(press(&mut keys, "alt-я"), sym(0x0100_044F, true));
        assert_eq!(press(&mut keys, "cmd-c"), sym(0x63, true));
    }

    #[test]
    fn a_shortcut_brings_modifiers_the_host_has_not_seen() {
        let mut keys = KeyForwarder::default();
        assert_eq!(
            keys.key_down(&stroke("ctrl-c")).unwrap(),
            [sym(CONTROL_L, true).unwrap(), sym(0x63, true).unwrap()]
        );
        assert_eq!(
            keys.modifiers_changed(Modifiers::none()),
            [sym(CONTROL_L, false).unwrap()]
        );
    }

    #[test]
    fn swapped_shortcuts_press_and_release_the_other_modifier() {
        let mut keys = KeyForwarder {
            swap_ctrl_cmd: true,
            ..Default::default()
        };
        for (source, modifier, key) in [("ctrl-c", SUPER_L, 0x63), ("cmd-v", CONTROL_L, 0x76)] {
            // The swap outlives a reset.
            keys.reset();
            assert_eq!(
                keys.key_down(&stroke(source)).unwrap(),
                [sym(modifier, true).unwrap(), sym(key, true).unwrap()]
            );
            assert_eq!(keys.key_up(&stroke(source)), sym(key, false));
            assert_eq!(
                keys.modifiers_changed(Modifiers::none()),
                [sym(modifier, false).unwrap()]
            );
        }
        let others = Modifiers {
            alt: true,
            shift: true,
            ..Modifiers::none()
        };
        assert_eq!(
            keys.modifiers_changed(others),
            [sym(ALT_L, true).unwrap(), sym(SHIFT_L, true).unwrap()]
        );
    }

    #[test]
    fn a_symbol_does_not_stay_held_when_shift_goes_first() {
        let mut keys = KeyForwarder::default();
        let control = Modifiers::control();
        keys.modifiers_changed(Modifiers {
            shift: true,
            ..control
        });
        // As GPUI reports Ctrl+Shift+1 on Windows.
        assert_eq!(
            keys.key_down(&stroke("ctrl-!")).unwrap(),
            [sym(0x21, true).unwrap()]
        );
        assert_eq!(
            keys.modifiers_changed(control),
            [sym(0x21, false).unwrap(), sym(SHIFT_L, false).unwrap()]
        );
        assert_eq!(keys.key_up(&stroke("ctrl-1")), None);
    }

    #[test]
    fn release_matches_the_press_after_modifiers_change() {
        let mut keys = KeyForwarder::default();
        keys.key_down(&stroke("ctrl-c"));
        assert_eq!(keys.key_up(&stroke("c")), sym(0x63, false));
        assert_eq!(keys.key_up(&stroke("c")), None);
    }

    #[test]
    fn only_changed_modifiers_are_sent() {
        let mut keys = KeyForwarder::default();
        let control = Modifiers::control();
        assert_eq!(
            keys.modifiers_changed(control),
            [sym(CONTROL_L, true).unwrap()]
        );
        assert_eq!(keys.modifiers_changed(control), []);
        assert_eq!(
            keys.modifiers_changed(Modifiers::shift()),
            [sym(CONTROL_L, false).unwrap(), sym(SHIFT_L, true).unwrap()]
        );
    }
}
