//! Sends the gamepads of this device to the host of the focused session, and plays their rumble.
//!
//! One thread serves all sessions, from the first that needs it until the app ends: gilrs leaves a
//! thread behind for each `Gilrs` that is dropped.

use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::sync::mpsc::{channel, Receiver, RecvTimeoutError, Sender, TryRecvError};
use std::sync::OnceLock;
use std::thread;
use std::time::{Duration, Instant};

use gilrs::ff::{BaseEffect, BaseEffectType, Effect, EffectBuilder};
use gilrs::{Axis, Button, Gamepad, GamepadId, Gilrs, GilrsBuilder};
use iris_proto::frame::{gamepad_buttons as bits, GamepadState, MAX_GAMEPADS};
use tokio::sync::mpsc::WeakUnboundedSender;

use crate::client::ClientCommand;

/// Between looks at the gamepads while they are sent.
const TICK: Duration = Duration::from_millis(4);
/// While no session has the focus.
const IDLE_TICK: Duration = Duration::from_millis(100);
/// Frames can get lost, so what is held is repeated.
const REPEAT: Duration = Duration::from_millis(100);
/// How often it is repeated that nothing is held any more.
const RELEASE_REPEATS: u8 = 3;
/// Of the way to the edge. Sticks rarely come to rest in the exact middle.
const DEADZONE: f32 = 0.05;

const BUTTONS: [(Button, u16); 15] = [
    (Button::DPadUp, bits::DPAD_UP),
    (Button::DPadDown, bits::DPAD_DOWN),
    (Button::DPadLeft, bits::DPAD_LEFT),
    (Button::DPadRight, bits::DPAD_RIGHT),
    (Button::Start, bits::START),
    (Button::Select, bits::BACK),
    (Button::LeftThumb, bits::LEFT_THUMB),
    (Button::RightThumb, bits::RIGHT_THUMB),
    (Button::LeftTrigger, bits::LEFT_SHOULDER),
    (Button::RightTrigger, bits::RIGHT_SHOULDER),
    (Button::Mode, bits::GUIDE),
    (Button::South, bits::A),
    (Button::East, bits::B),
    (Button::West, bits::X),
    (Button::North, bits::Y),
];

/// How fast the host wants the motors of a gamepad to run from now on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rumble {
    pub index: u8,
    /// The heavy motor.
    pub low_freq: u16,
    /// The light motor.
    pub high_freq: u16,
}

enum Message {
    Activate(u64, WeakUnboundedSender<ClientCommand>),
    Deactivate(u64),
    Rumble(u64, Rumble),
}

static THREAD: OnceLock<Sender<Message>> = OnceLock::new();

/// The part of one session.
pub struct SessionGamepads {
    id: u64,
    /// Weak, because a sender would keep the session open.
    commands: WeakUnboundedSender<ClientCommand>,
    active: bool,
}

impl SessionGamepads {
    pub fn new(commands: WeakUnboundedSender<ClientCommand>) -> Self {
        static NEXT_ID: AtomicU64 = AtomicU64::new(0);
        Self {
            id: NEXT_ID.fetch_add(1, Relaxed),
            commands,
            active: false,
        }
    }

    /// Whether the host gets the gamepads. It must have [`Capabilities::GAMEPAD`].
    ///
    /// [`Capabilities::GAMEPAD`]: iris_proto::protocol::Capabilities::GAMEPAD
    pub fn set_active(&mut self, active: bool) {
        if active == self.active {
            return;
        }
        self.active = active;
        // Tests of the views must not touch this machine's gamepads. On CI, that crashed Windows.
        if cfg!(test) {
            return;
        }
        let _ = if active {
            let thread = THREAD.get_or_init(|| {
                let (sender, messages) = channel();
                thread::spawn(move || run(messages));
                sender
            });
            thread.send(Message::Activate(self.id, self.commands.clone()))
        } else {
            tell(Message::Deactivate(self.id));
            Ok(())
        };
    }

    #[cfg(test)]
    pub fn is_active(&self) -> bool {
        self.active
    }

    /// Plays what the host sends, while this session is active.
    pub fn rumbler(&self) -> impl Fn(Rumble) + Send + 'static {
        let id = self.id;
        move |rumble| tell(Message::Rumble(id, rumble))
    }
}

impl Drop for SessionGamepads {
    fn drop(&mut self) {
        self.set_active(false);
    }
}

fn tell(message: Message) {
    if let Some(thread) = THREAD.get() {
        // Fails if this device has no way to read gamepads.
        let _ = thread.send(message);
    }
}

/// The session that gets the input.
struct Target {
    id: u64,
    commands: WeakUnboundedSender<ClientCommand>,
    /// Otherwise it only hears that nothing is held any more.
    active: bool,
}

impl Target {
    fn send(&self, index: usize, state: GamepadState) {
        if let Some(commands) = self.commands.upgrade() {
            let index = index as u8;
            let _ = commands.send(ClientCommand::SendGamepad { index, state });
        }
    }
}

/// A gamepad, which keeps its index until it is unplugged.
#[derive(Default)]
struct Slot {
    gamepad: Option<GamepadId>,
    outgoing: Outgoing,
    /// Stops when dropped.
    rumble: Option<Effect>,
}

/// What the host was told about a gamepad.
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
        } else if self.sent.is_none_or(|sent| now - sent < REPEAT) {
            return false;
        } else if state == GamepadState::default() {
            if self.repeats == 0 {
                return false;
            }
            self.repeats -= 1;
        }
        self.sent = Some(now);
        true
    }
}

fn run(messages: Receiver<Message>) {
    // The filters would add larger dead zones.
    let Ok(mut gilrs) = GilrsBuilder::new().with_default_filters(false).build() else {
        return;
    };
    let mut slots: [Slot; MAX_GAMEPADS as usize] = Default::default();
    let mut target: Option<Target> = None;
    loop {
        let active = target.as_ref().is_some_and(|target| target.active);
        // Waiting for a message with a limit takes up to 16 ms on Windows; sleeping doesn't.
        let mut next = if active {
            thread::sleep(TICK);
            messages.try_recv()
        } else {
            messages.recv_timeout(IDLE_TICK).map_err(|e| match e {
                RecvTimeoutError::Timeout => TryRecvError::Empty,
                RecvTimeoutError::Disconnected => TryRecvError::Disconnected,
            })
        };
        while let Ok(message) = next {
            handle(message, &mut target, &mut slots, &mut gilrs);
            next = messages.try_recv();
        }
        if matches!(next, Err(TryRecvError::Disconnected)) {
            return;
        }

        // Also without a target, so that nothing piles up.
        while gilrs.next_event().is_some() {}
        assign(&mut slots, &gilrs);
        let Some(target) = &target else { continue };
        for (index, slot) in slots.iter_mut().enumerate() {
            let gamepad = slot.gamepad.filter(|_| target.active);
            let state = gamepad
                .and_then(|id| gilrs.connected_gamepad(id))
                .map_or_else(GamepadState::default, |gamepad| read(&gamepad));
            if slot.outgoing.is_due(state, Instant::now()) {
                target.send(index, state);
            }
        }
    }
}

fn handle(message: Message, target: &mut Option<Target>, slots: &mut [Slot], gilrs: &mut Gilrs) {
    match message {
        Message::Activate(id, commands) => {
            // The focus can reach the next window before it has left the last one.
            if let Some(last) = target.take().filter(|last| last.id != id) {
                for (index, slot) in slots.iter_mut().enumerate() {
                    slot.rumble = None;
                    if slot.outgoing.sent.is_some() {
                        for _ in 0..RELEASE_REPEATS {
                            last.send(index, GamepadState::default());
                        }
                    }
                }
            }
            for slot in slots {
                slot.outgoing = Outgoing::default();
            }
            *target = Some(Target {
                id,
                commands,
                active: true,
            });
        }
        Message::Deactivate(id) => {
            if let Some(target) = target.as_mut().filter(|target| target.id == id) {
                target.active = false;
                for slot in slots {
                    slot.rumble = None;
                }
            }
        }
        Message::Rumble(id, rumble) => {
            let active = target.as_ref().is_some_and(|t| t.id == id && t.active);
            let slot = slots.get_mut(usize::from(rumble.index));
            if let Some(slot) = slot.filter(|_| active) {
                slot.rumble = slot.gamepad.and_then(|id| play(rumble, id, gilrs));
            }
        }
    }
}

/// `None` if the motors stop, or if the gamepad has none that work here.
fn play(rumble: Rumble, gamepad: GamepadId, gilrs: &mut Gilrs) -> Option<Effect> {
    if (rumble.low_freq, rumble.high_freq) == (0, 0) {
        return None;
    }
    let motor = |kind| BaseEffect {
        kind,
        ..Default::default()
    };
    let effect = EffectBuilder::new()
        .add_effect(motor(BaseEffectType::Strong {
            magnitude: rumble.low_freq,
        }))
        .add_effect(motor(BaseEffectType::Weak {
            magnitude: rumble.high_freq,
        }))
        .gamepads(&[gamepad])
        .finish(gilrs)
        .ok()?;
    effect.play().ok()?;
    Some(effect)
}

/// Gives new gamepads the first free indexes, and frees those of gamepads that are gone.
fn assign(slots: &mut [Slot], gilrs: &Gilrs) {
    for slot in slots.iter_mut() {
        if slot
            .gamepad
            .is_some_and(|id| gilrs.connected_gamepad(id).is_none())
        {
            slot.gamepad = None;
            slot.rumble = None;
        }
    }
    for (id, _) in gilrs.gamepads() {
        if slots.iter().any(|slot| slot.gamepad == Some(id)) {
            continue;
        }
        if let Some(free) = slots.iter_mut().find(|slot| slot.gamepad.is_none()) {
            free.gamepad = Some(id);
        }
    }
}

fn read(gamepad: &Gamepad) -> GamepadState {
    state_of(
        |button| gamepad.is_pressed(button),
        |button| gamepad.button_data(button).map_or(0.0, |data| data.value()),
        |axis| gamepad.value(axis),
    )
}

fn state_of(
    pressed: impl Fn(Button) -> bool,
    trigger: impl Fn(Button) -> f32,
    axis: impl Fn(Axis) -> f32,
) -> GamepadState {
    let mut buttons = BUTTONS
        .iter()
        .filter(|(button, _)| pressed(*button))
        .fold(0, |all, (_, bit)| all | bit);
    // Some gamepads have a D-pad of axes.
    let (x, y) = (axis(Axis::DPadX), axis(Axis::DPadY));
    for (held, bit) in [
        (x < -0.5, bits::DPAD_LEFT),
        (x > 0.5, bits::DPAD_RIGHT),
        (y < -0.5, bits::DPAD_DOWN),
        (y > 0.5, bits::DPAD_UP),
    ] {
        if held {
            buttons |= bit;
        }
    }
    let (lx, ly) = stick(axis(Axis::LeftStickX), axis(Axis::LeftStickY));
    let (rx, ry) = stick(axis(Axis::RightStickX), axis(Axis::RightStickY));
    let trigger = |button| (trigger(button) * 255.0).round() as u8;
    GamepadState {
        buttons,
        left_trigger: trigger(Button::LeftTrigger2),
        right_trigger: trigger(Button::RightTrigger2),
        lx,
        ly,
        rx,
        ry,
    }
}

fn stick(x: f32, y: f32) -> (i16, i16) {
    if x.hypot(y) < DEADZONE {
        return (0, 0);
    }
    // One more than fits at the positive end, which the conversion clamps.
    let scale = |value: f32| (value * 32768.0) as i16;
    (scale(x), scale(y))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn controls_map_to_an_xbox_gamepad() {
        let state = state_of(
            |button| matches!(button, Button::South | Button::Select),
            |button| {
                if button == Button::LeftTrigger2 {
                    1.0
                } else {
                    0.5
                }
            },
            |axis| match axis {
                Axis::LeftStickX => -1.0,
                Axis::LeftStickY => 1.0,
                Axis::RightStickX => 0.03,
                Axis::RightStickY => -0.03,
                Axis::DPadY => 1.0,
                _ => 0.0,
            },
        );
        let expected = GamepadState {
            buttons: bits::A | bits::BACK | bits::DPAD_UP,
            left_trigger: 255,
            right_trigger: 128,
            lx: i16::MIN,
            ly: i16::MAX,
            rx: 0,
            ry: 0,
        };
        assert_eq!(state, expected);
    }

    #[test]
    fn held_input_is_repeated_and_an_idle_gamepad_is_silent() {
        let start = Instant::now();
        let mut outgoing = Outgoing::default();
        // How many frames ten seconds of the same state take.
        let mut frames = |state, from: u64| {
            (from..from + 10_000)
                .step_by(4)
                .filter(|ms| outgoing.is_due(state, start + Duration::from_millis(*ms)))
                .count()
        };
        let idle = GamepadState::default();
        let held = GamepadState { lx: 1, ..idle };
        assert_eq!(frames(idle, 0), 0);
        assert_eq!(frames(held, 10_000), 100);
        assert_eq!(frames(idle, 20_000), 1 + usize::from(RELEASE_REPEATS));
        assert_eq!(frames(idle, 30_000), 0);
    }
}
