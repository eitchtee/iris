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
    modifiers: Modifiers,
    /// GPUI key name to the keysym sent for its press. The name of a key can stay the same while
    /// its symbol changes with the modifiers.
    held: HashMap<String, u32>,
}

impl KeyForwarder {
    /// `None` leaves the key to the text input system, which handles layouts, dead keys and IMEs.
    pub fn key_down(&mut self, keystroke: &Keystroke) -> Option<InputEvent> {
        let modifiers = &keystroke.modifiers;
        let shortcut = modifiers.control || modifiers.alt || modifiers.platform;
        let keysym = match named_keysym(&keystroke.key) {
            Some(keysym) => keysym,
            None if shortcut => char_keysym(single_char(&keystroke.key)?),
            None => return None,
        };
        self.held.insert(keystroke.key.clone(), keysym);
        Some(InputEvent::KeySym { keysym, down: true })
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
        [
            (before.control, now.control, CONTROL_L),
            (before.alt, now.alt, ALT_L),
            (before.shift, now.shift, SHIFT_L),
            (before.platform, now.platform, SUPER_L),
        ]
        .into_iter()
        .filter(|(before, now, _)| before != now)
        .map(|(_, down, keysym)| InputEvent::KeySym { keysym, down })
        .collect()
    }

    /// Forgets everything held; the caller sends `ReleaseAllKeys`.
    pub fn reset(&mut self) {
        *self = Self::default();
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

    #[test]
    fn typing_is_text_and_the_rest_is_keysyms() {
        let mut keys = KeyForwarder::default();
        assert_eq!(keys.key_down(&stroke("a")), None);
        assert_eq!(keys.key_down(&stroke("f")), None);
        assert_eq!(keys.key_up(&stroke("a")), None);
        assert_eq!(keys.key_down(&stroke("ctrl-c")), sym(0x63, true));
        assert_eq!(keys.key_down(&stroke("enter")), sym(0xFF0D, true));
        assert_eq!(keys.key_down(&stroke("f1")), sym(0xFFBE, true));
        assert_eq!(keys.key_down(&stroke("f12")), sym(0xFFC9, true));
        assert_eq!(keys.key_down(&stroke("alt-я")), sym(0x0100_044F, true));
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
