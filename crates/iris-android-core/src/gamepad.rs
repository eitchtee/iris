//! What the host was told about each gamepad, and when it has to hear it again.
//!
//! shortcut: the same rules as in `iris-app/src/gamepad.rs`, see [`crate::client`].

use std::time::{Duration, Instant};

use iris_proto::frame::{GamepadState, MAX_GAMEPADS};

use crate::client::ClientCommand;

/// Frames can get lost, so what is held is repeated.
const REPEAT: Duration = Duration::from_millis(100);
/// How often it is repeated that nothing is held any more.
const RELEASE_REPEATS: u8 = 3;

/// `None` for an index that hosts ignore. Values that are out of range are clamped.
pub fn command(
    index: i32,
    buttons: i32,
    triggers: [i32; 2],
    axes: [i32; 4],
) -> Option<ClientCommand> {
    let index = u8::try_from(index).ok().filter(|i| *i < MAX_GAMEPADS)?;
    let [left_trigger, right_trigger] = triggers.map(|value| value.clamp(0, 255) as u8);
    let [lx, ly, rx, ry] = axes.map(|v| v.clamp(i16::MIN.into(), i16::MAX.into()) as i16);
    let state = GamepadState {
        buttons: buttons as u16,
        left_trigger,
        right_trigger,
        lx,
        ly,
        rx,
        ry,
    };
    Some(ClientCommand::SendGamepad { index, state })
}

/// What the host was told about a gamepad on this connection.
#[derive(Default)]
struct Outgoing {
    state: GamepadState,
    sent: Option<Instant>,
    repeats: u8,
}

impl Outgoing {
    /// Whether to send `state` now. A gamepad that nobody touches sends nothing.
    fn is_due(&mut self, state: GamepadState, now: Instant) -> bool {
        if state != self.state {
            self.state = state;
            self.repeats = RELEASE_REPEATS;
        } else if self.next_repeat().is_none_or(|next| now < next) {
            return false;
        } else if state == GamepadState::default() {
            self.repeats -= 1;
        }
        self.sent = Some(now);
        true
    }

    fn next_repeat(&self) -> Option<Instant> {
        let silent = self.state == GamepadState::default() && self.repeats == 0;
        self.sent.filter(|_| !silent).map(|sent| sent + REPEAT)
    }
}

#[derive(Default)]
pub struct Gamepads([Outgoing; MAX_GAMEPADS as usize]);

impl Gamepads {
    /// Whether the host needs to hear this now.
    pub fn is_due(&mut self, index: u8, state: GamepadState, now: Instant) -> bool {
        let gamepad = self.0.get_mut(usize::from(index));
        gamepad.is_some_and(|gamepad| gamepad.is_due(state, now))
    }

    /// The next repetition, and when it is due.
    pub fn next_repeat(&self) -> Option<(Instant, ClientCommand)> {
        let waiting = (0..).zip(&self.0).filter_map(|(index, gamepad)| {
            let state = gamepad.state;
            Some((
                gamepad.next_repeat()?,
                ClientCommand::SendGamepad { index, state },
            ))
        });
        waiting.min_by_key(|(due, _)| *due)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numbers_from_kotlin_are_kept_in_range() {
        let state = GamepadState {
            buttons: 0x8001,
            left_trigger: 255,
            right_trigger: 0,
            lx: i16::MIN,
            ly: i16::MAX,
            rx: -5,
            ry: 0,
        };
        assert_eq!(
            command(3, 0x8001, [300, -1], [-40_000, 40_000, -5, 0]),
            Some(ClientCommand::SendGamepad { index: 3, state })
        );
        assert_eq!(command(4, 1, [0; 2], [0; 4]), None);
        assert_eq!(command(-1, 1, [0; 2], [0; 4]), None);
    }

    #[test]
    fn held_input_is_repeated_and_an_idle_gamepad_is_silent() {
        let start = Instant::now();
        let idle = GamepadState::default();
        let held = GamepadState { lx: 1, ..idle };
        let mut gamepads = Gamepads::default();
        assert!(!gamepads.is_due(0, idle, start));
        assert!(gamepads.next_repeat().is_none());

        assert!(gamepads.is_due(0, held, start));
        assert!(!gamepads.is_due(0, held, start));
        // Lets time pass until there is nothing to repeat, or for ten repetitions.
        let run = |gamepads: &mut Gamepads| {
            let mut last = start;
            for count in 0..10 {
                let Some((due, command)) = gamepads.next_repeat() else {
                    return (count, last);
                };
                let ClientCommand::SendGamepad { index, state } = command else {
                    panic!("{command:?}")
                };
                assert!(gamepads.is_due(index, state, due));
                last = due;
            }
            (10, last)
        };
        assert_eq!(run(&mut gamepads), (10, start + 10 * REPEAT));

        assert!(gamepads.is_due(0, idle, start));
        assert_eq!(run(&mut gamepads), (3, start + 3 * REPEAT));
        assert!(!gamepads.is_due(0, idle, start + 9 * REPEAT));
    }

    #[test]
    fn the_gamepad_that_waited_longest_is_repeated_first() {
        let start = Instant::now();
        let held = GamepadState {
            buttons: 1,
            ..Default::default()
        };
        let mut gamepads = Gamepads::default();
        assert!(gamepads.is_due(2, held, start));
        assert!(gamepads.is_due(0, held, start + REPEAT / 2));
        let command = ClientCommand::SendGamepad {
            index: 2,
            state: held,
        };
        assert_eq!(gamepads.next_repeat(), Some((start + REPEAT, command)));
    }
}
