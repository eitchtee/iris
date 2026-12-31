//! Injects what a client types and points at, for both input modes.
//!
//! [`InputInjector`] is what an OS can do, and [`HeldInput`] decides what to ask of it: it knows
//! what is held, so everything that goes down also comes up. [`LiveInput`] runs both on a thread.

use std::sync::{mpsc, Arc};
use std::thread::JoinHandle;

use iris_proto::hid::HidUsage;
use iris_proto::protocol::{DisplayInfo, InputEvent, MouseButton};
use parking_lot::Mutex;

pub use platform::NativeInputInjector;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyAction {
    Down,
    /// Down while already held.
    Repeat,
    Up,
}

/// Input as the OS takes it. Implementations needn't guard against keys or buttons going up or
/// down twice; [`HeldInput`] does.
pub trait InputInjector: Send {
    /// To a position on a display, from 0.0 to 1.0 on each axis.
    fn move_to(&mut self, display: &DisplayInfo, x: f32, y: f32);
    /// By raw mouse counts, for games.
    fn move_by(&mut self, dx: i32, dy: i32);
    fn button(&mut self, button: MouseButton, down: bool);
    /// Wheel notches, possibly fractional; positive is right and up.
    fn scroll(&mut self, dx: f32, dy: f32);
    /// A physical key. The host's layout decides what it types.
    fn raw_key(&mut self, usage: HidUsage, action: KeyAction);
    /// An X11 keysym. While `shortcut`, a character presses its key instead of being typed.
    fn key_sym(&mut self, keysym: u32, action: KeyAction, shortcut: bool);
    /// Text without line breaks or tabs.
    fn text(&mut self, text: &str);
    fn wake_display(&mut self);
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Held {
    Key(HidUsage),
    KeySym(u32),
    Button(MouseButton),
}

impl Held {
    /// Ctrl, Alt, the Windows key or Command: with it, characters are shortcuts, not text.
    fn makes_shortcuts(&self) -> bool {
        match *self {
            Self::Key(key) => matches!(
                key,
                HidUsage::LEFT_CTRL
                    | HidUsage::RIGHT_CTRL
                    | HidUsage::LEFT_ALT
                    | HidUsage::RIGHT_ALT
                    | HidUsage::LEFT_META
                    | HidUsage::RIGHT_META
            ),
            // Control, Meta, Alt and Super.
            Self::KeySym(keysym) => matches!(keysym, 0xffe3 | 0xffe4 | 0xffe7..=0xffec),
            Self::Button(_) => false,
        }
    }
}

const KEYSYM_TAB: u32 = 0xff09;
const KEYSYM_RETURN: u32 = 0xff0d;
/// AltGr. The characters that arrive are already what it makes of them.
const KEYSYM_LEVEL3_SHIFT: u32 = 0xfe03;

/// Applies input events, and releases whatever is still held when it is dropped.
pub struct HeldInput<I: InputInjector> {
    injector: I,
    /// In the order it went down.
    held: Vec<Held>,
}

impl<I: InputInjector> HeldInput<I> {
    pub fn new(injector: I) -> Self {
        Self {
            injector,
            held: Vec::new(),
        }
    }

    /// `display` is the one absolute positions refer to; without it they are ignored.
    pub fn apply(&mut self, event: InputEvent, display: Option<&DisplayInfo>) {
        if crate::protected_windows::blocks(&event, display) {
            return;
        }
        match event {
            InputEvent::MouseMoveAbs { x, y, .. } => {
                if let Some(display) = display {
                    self.injector.move_to(display, x, y);
                }
            }
            InputEvent::MouseMoveRel { dx, dy } => self.injector.move_by(dx, dy),
            InputEvent::MouseButton { button, down } => {
                match self.track(Held::Button(button), down) {
                    Some(KeyAction::Down) => self.injector.button(button, true),
                    Some(KeyAction::Up) => self.injector.button(button, false),
                    Some(KeyAction::Repeat) | None => {}
                }
            }
            InputEvent::MouseScroll { dx, dy } => self
                .injector
                .scroll(dx.clamp(-100.0, 100.0), dy.clamp(-100.0, 100.0)),
            InputEvent::KeySym {
                keysym: KEYSYM_LEVEL3_SHIFT,
                ..
            } => {}
            InputEvent::KeySym { keysym, down } => {
                let shortcut = self.held.iter().any(Held::makes_shortcuts);
                if let Some(action) = self.track(Held::KeySym(keysym), down) {
                    self.injector.key_sym(keysym, action, shortcut);
                }
            }
            InputEvent::RawKey { hid_usage, down } => {
                if let Some(action) = self.track(Held::Key(hid_usage), down) {
                    self.injector.raw_key(hid_usage, action);
                }
            }
            InputEvent::TextInput { text } => self.text(&text),
            InputEvent::ReleaseAllKeys => self.release_all(),
        }
    }

    pub fn wake_display(&mut self) {
        self.injector.wake_display();
    }

    /// Presses a shortcut of the system, with nothing else held. Protected windows don't stop it,
    /// because it is none of their keys.
    pub fn shortcut(&mut self, modifiers: &[HidUsage], keysym: u32) {
        self.release_all();
        for modifier in modifiers {
            self.injector.raw_key(*modifier, KeyAction::Down);
        }
        for action in [KeyAction::Down, KeyAction::Up] {
            self.injector.key_sym(keysym, action, true);
        }
        for modifier in modifiers.iter().rev() {
            self.injector.raw_key(*modifier, KeyAction::Up);
        }
    }

    /// Lets go of everything held, last pressed first.
    pub fn release_all(&mut self) {
        while let Some(held) = self.held.pop() {
            match held {
                Held::Key(usage) => self.injector.raw_key(usage, KeyAction::Up),
                Held::KeySym(keysym) => self.injector.key_sym(keysym, KeyAction::Up, false),
                Held::Button(button) => self.injector.button(button, false),
            }
        }
    }

    /// What the change amounts to. `None` for the release of something that isn't held.
    fn track(&mut self, input: Held, down: bool) -> Option<KeyAction> {
        match (self.held.iter().position(|h| *h == input), down) {
            (None, true) => {
                self.held.push(input);
                Some(KeyAction::Down)
            }
            (Some(_), true) => Some(KeyAction::Repeat),
            (Some(i), false) => {
                self.held.remove(i);
                Some(KeyAction::Up)
            }
            (None, false) => None,
        }
    }

    /// Many programs ignore line breaks and tabs that don't come from their keys.
    fn text(&mut self, text: &str) {
        let text = text.replace("\r\n", "\n");
        for part in text.split_inclusive(['\n', '\r', '\t']) {
            let typed = part.trim_end_matches(['\n', '\r', '\t']);
            if !typed.is_empty() {
                self.injector.text(typed);
            }
            let keysym = match part.chars().last() {
                Some('\t') => KEYSYM_TAB,
                Some('\n' | '\r') => KEYSYM_RETURN,
                _ => continue,
            };
            for action in [KeyAction::Down, KeyAction::Up] {
                self.injector.key_sym(keysym, action, false);
            }
        }
    }
}

impl<I: InputInjector> Drop for HeldInput<I> {
    fn drop(&mut self) {
        self.release_all();
    }
}

enum Command {
    Event(InputEvent, Option<DisplayInfo>),
    WakeDisplay,
    Shortcut(&'static [HidUsage], u32),
}

/// A thread that injects input in the order it was sent, so that callers never wait for the OS.
/// Dropping this finishes what was sent and releases everything held.
pub struct LiveInput {
    commands: Option<mpsc::Sender<Command>>,
    thread: Option<JoinHandle<()>>,
}

impl LiveInput {
    pub fn spawn(injector: impl InputInjector + 'static) -> std::io::Result<Self> {
        let (commands, incoming) = mpsc::channel();
        let thread = std::thread::Builder::new()
            .name("input".into())
            .spawn(move || {
                let mut input = HeldInput::new(injector);
                for command in incoming {
                    match command {
                        Command::Event(event, display) => input.apply(event, display.as_ref()),
                        Command::WakeDisplay => input.wake_display(),
                        Command::Shortcut(modifiers, keysym) => input.shortcut(modifiers, keysym),
                    }
                }
            })?;
        Ok(Self {
            commands: Some(commands),
            thread: Some(thread),
        })
    }

    /// See [`HeldInput::apply`].
    pub fn send(&self, event: InputEvent, display: Option<&DisplayInfo>) {
        let display = display.filter(|_| matches!(event, InputEvent::MouseMoveAbs { .. }));
        self.command(Command::Event(event, display.cloned()));
    }

    pub fn wake_display(&self) {
        self.command(Command::WakeDisplay);
    }

    /// See [`HeldInput::shortcut`].
    pub fn shortcut(&self, modifiers: &'static [HidUsage], keysym: u32) {
        self.command(Command::Shortcut(modifiers, keysym));
    }

    fn command(&self, command: Command) {
        if let Some(commands) = &self.commands {
            if commands.send(command).is_err() {
                log::error!("the input thread is gone");
            }
        }
    }
}

impl Drop for LiveInput {
    fn drop(&mut self) {
        self.commands = None;
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// What a [`MockInputInjector`] was asked to do.
#[derive(Debug, Clone, PartialEq)]
pub enum Injected {
    MoveTo {
        display_id: String,
        x: f32,
        y: f32,
    },
    MoveBy(i32, i32),
    Button(MouseButton, bool),
    Scroll(f32, f32),
    RawKey(HidUsage, KeyAction),
    KeySym {
        keysym: u32,
        action: KeyAction,
        shortcut: bool,
    },
    Text(String),
    WakeDisplay,
}

/// Only remembers what it was asked to do, for tests. Clones share their memory.
#[derive(Debug, Clone, Default)]
pub struct MockInputInjector(Arc<Mutex<Vec<Injected>>>);

impl MockInputInjector {
    /// Everything since the last call.
    pub fn take(&self) -> Vec<Injected> {
        std::mem::take(&mut self.0.lock())
    }

    fn record(&self, injected: Injected) {
        self.0.lock().push(injected);
    }
}

impl InputInjector for MockInputInjector {
    fn move_to(&mut self, display: &DisplayInfo, x: f32, y: f32) {
        let display_id = display.id.clone();
        self.record(Injected::MoveTo { display_id, x, y });
    }

    fn move_by(&mut self, dx: i32, dy: i32) {
        self.record(Injected::MoveBy(dx, dy));
    }

    fn button(&mut self, button: MouseButton, down: bool) {
        self.record(Injected::Button(button, down));
    }

    fn scroll(&mut self, dx: f32, dy: f32) {
        self.record(Injected::Scroll(dx, dy));
    }

    fn raw_key(&mut self, usage: HidUsage, action: KeyAction) {
        self.record(Injected::RawKey(usage, action));
    }

    fn key_sym(&mut self, keysym: u32, action: KeyAction, shortcut: bool) {
        self.record(Injected::KeySym {
            keysym,
            action,
            shortcut,
        });
    }

    fn text(&mut self, text: &str) {
        self.record(Injected::Text(text.into()));
    }

    fn wake_display(&mut self) {
        self.record(Injected::WakeDisplay);
    }
}

/// Where a position on a display, from 0.0 to 1.0 on each axis, is on the whole desktop.
///
/// The result is in the units of [`DisplayInfo`], which are those the OS places input in, so
/// `scale_factor` plays no part.
pub fn global_point(display: &DisplayInfo, x: f32, y: f32) -> (f64, f64) {
    let along = |start: i32, size: u32, at: f32| {
        let size = f64::from(size);
        // 1.0 is still on this display, not the first pixel of the next one.
        let last = (size - 1.0).max(0.0);
        f64::from(start) + (f64::from(at) * size).clamp(0.0, last)
    };
    (
        along(display.x, display.width, x),
        along(display.y, display.height, y),
    )
}

/// The rectangle around all monitors. Its corner is negative when one of them is to the left of
/// the primary one or above it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VirtualDesktop {
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
}

impl VirtualDesktop {
    /// A desktop position in the 0..=65535 range of `MOUSEEVENTF_VIRTUALDESK`.
    pub fn normalize(&self, (x, y): (f64, f64)) -> (i32, i32) {
        let along = |start: i32, size: i32, at: f64| {
            let size = i64::from(size.max(1));
            let pixel = (at.floor() as i64 - i64::from(start)).clamp(0, size - 1);
            // Windows maps n back to n * size / 65536 pixels; aim at the pixel's centre.
            ((pixel * 65536 + 32768) / size) as i32
        };
        (along(self.x, self.width, x), along(self.y, self.height, y))
    }
}

/// Collects fractions of a scroll step until they make a whole one.
#[cfg(any(target_os = "windows", target_os = "macos", test))]
#[derive(Default)]
struct Steps(f64);

#[cfg(any(target_os = "windows", target_os = "macos", test))]
impl Steps {
    fn add(&mut self, amount: f64) -> i32 {
        // What is left of the other direction would delay turning around.
        if self.0 * amount < 0.0 {
            self.0 = 0.0;
        }
        self.0 += amount;
        let whole = self.0.trunc();
        self.0 -= whole;
        whole as i32
    }
}

/// The macOS keycode that types a character on a US keyboard, and whether it needs Shift.
#[cfg(any(target_os = "macos", test))]
fn us_keycode_with_shift(c: char) -> Option<(u16, bool)> {
    const PLAIN: &[u8] = b"1234567890-=[]\\;'`,./";
    const SHIFTED: &str = "!@#$%^&*()_+{}|:\"~<>?";
    let (key, shift) = match SHIFTED.find(c) {
        Some(i) => (PLAIN[i], true),
        None => (
            u8::try_from(c).ok()?.to_ascii_lowercase(),
            c.is_ascii_uppercase(),
        ),
    };
    let usage = match key {
        b'a'..=b'z' => HidUsage(HidUsage::A.0 + u16::from(key - b'a')),
        b'1'..=b'9' => HidUsage(HidUsage::DIGIT_1.0 + u16::from(key - b'1')),
        b'0' => HidUsage::DIGIT_0,
        b' ' => HidUsage::SPACE,
        b'-' => HidUsage::MINUS,
        b'=' => HidUsage::EQUAL,
        b'[' => HidUsage::LEFT_BRACKET,
        b']' => HidUsage::RIGHT_BRACKET,
        b'\\' => HidUsage::BACKSLASH,
        b';' => HidUsage::SEMICOLON,
        b'\'' => HidUsage::QUOTE,
        b'`' => HidUsage::GRAVE,
        b',' => HidUsage::COMMA,
        b'.' => HidUsage::PERIOD,
        b'/' => HidUsage::SLASH,
        _ => return None,
    };
    Some((iris_proto::hid::hid_to_macos_keycode(usage)?, shift))
}

/// The `NX_KEYTYPE_*` of a media key.
#[cfg(target_os = "macos")]
fn mac_media_key(keysym: u32) -> Option<isize> {
    Some(match keysym {
        0x1008ff11 => 1,  // volume down
        0x1008ff12 => 7,  // mute
        0x1008ff13 => 0,  // volume up
        0x1008ff14 => 16, // play and pause
        0x1008ff16 => 18, // previous
        0x1008ff17 => 17, // next
        _ => return None,
    })
}

/// The flags that macOS expects on every event while modifier keys are held.
#[cfg(any(target_os = "macos", test))]
#[derive(Default)]
struct MacModifiers {
    /// Keycodes.
    held: Vec<u16>,
    caps_lock: bool,
}

#[cfg(any(target_os = "macos", test))]
impl MacModifiers {
    const CAPS_LOCK: u16 = 0x39;

    /// The flag of a modifier key, with the bit that tells left from right.
    fn flag(keycode: u16) -> Option<u64> {
        Some(match keycode {
            0x38 => 0x02_0002, // Shift
            0x3C => 0x02_0004,
            0x3B => 0x04_0001, // Control
            0x3E => 0x04_2000,
            0x3A => 0x08_0020, // Option
            0x3D => 0x08_0040,
            0x37 => 0x10_0008, // Command
            0x36 => 0x10_0010,
            Self::CAPS_LOCK => 0x01_0000,
            _ => return None,
        })
    }

    /// Returns whether the key is a modifier.
    fn update(&mut self, keycode: u16, action: KeyAction) -> bool {
        if Self::flag(keycode).is_none() {
            return false;
        }
        if keycode == Self::CAPS_LOCK {
            self.caps_lock ^= action == KeyAction::Down;
        } else {
            self.held.retain(|&k| k != keycode);
            if action != KeyAction::Up {
                self.held.push(keycode);
            }
        }
        true
    }

    fn flags(&self) -> u64 {
        let caps_lock = self.caps_lock.then_some(Self::CAPS_LOCK);
        let on = self.held.iter().copied().chain(caps_lock);
        on.filter_map(Self::flag).fold(0, |all, flag| all | flag)
    }

    /// The flags a real keyboard sets for the key itself. Shortcuts with arrows need them.
    fn own_flags(keycode: u16) -> u64 {
        const NUMERIC_PAD: u64 = 0x20_0000;
        const FUNCTION: u64 = 0x80_0000;
        match keycode {
            0x7B..=0x7E => NUMERIC_PAD | FUNCTION, // arrows
            0x41 | 0x43 | 0x45 | 0x47 | 0x4B | 0x4C | 0x4E | 0x51..=0x59 | 0x5B | 0x5C => {
                NUMERIC_PAD
            }
            // F1 to F20, Help, Home, End, Page Up, Page Down and Forward Delete.
            0x40
            | 0x4F
            | 0x50
            | 0x5A
            | 0x60..=0x65
            | 0x67
            | 0x69..=0x6B
            | 0x6D
            | 0x6F
            | 0x71..=0x7A => FUNCTION,
            _ => 0,
        }
    }
}

#[cfg(target_os = "windows")]
mod platform {
    use super::*;
    use crate::displays::PhysicalPixels;
    use crate::win::input::{
        extended, key_event, key_input, keysym_to_char, layout, modifier, mouse_input, named, send,
    };
    use iris_proto::hid::hid_to_win_scancode;
    use std::collections::HashMap;
    use windows::Win32::System::Power::{
        SetThreadExecutionState, ES_DISPLAY_REQUIRED, ES_SYSTEM_REQUIRED,
    };
    use windows::Win32::UI::Input::KeyboardAndMouse::*;
    use windows::Win32::UI::WindowsAndMessaging::{
        GetSystemMetrics, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN,
        SM_YVIRTUALSCREEN, WHEEL_DELTA, XBUTTON1, XBUTTON2,
    };

    /// Injects with `SendInput`.
    pub struct NativeInputInjector {
        /// What each held keysym pressed, with its extended flag: the layout may change meanwhile.
        keys: HashMap<u32, (VIRTUAL_KEY, bool)>,
        scroll: (Steps, Steps),
    }

    impl NativeInputInjector {
        pub fn new() -> Result<Self, String> {
            Ok(Self {
                keys: HashMap::new(),
                scroll: Default::default(),
            })
        }
    }

    impl InputInjector for NativeInputInjector {
        fn move_to(&mut self, display: &DisplayInfo, x: f32, y: f32) {
            let desktop = {
                let _dpi = PhysicalPixels::enter();
                unsafe {
                    VirtualDesktop {
                        x: GetSystemMetrics(SM_XVIRTUALSCREEN),
                        y: GetSystemMetrics(SM_YVIRTUALSCREEN),
                        width: GetSystemMetrics(SM_CXVIRTUALSCREEN),
                        height: GetSystemMetrics(SM_CYVIRTUALSCREEN),
                    }
                }
            };
            let (x, y) = desktop.normalize(global_point(display, x, y));
            let flags = MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK;
            send(&[mouse_input(x, y, 0, flags)]);
        }

        fn move_by(&mut self, dx: i32, dy: i32) {
            send(&[mouse_input(dx, dy, 0, MOUSEEVENTF_MOVE)]);
        }

        fn button(&mut self, button: MouseButton, down: bool) {
            let (press, release, data) = match button {
                MouseButton::Left => (MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP, 0),
                MouseButton::Right => (MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP, 0),
                MouseButton::Middle => (MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP, 0),
                MouseButton::Back => (MOUSEEVENTF_XDOWN, MOUSEEVENTF_XUP, XBUTTON1),
                MouseButton::Forward => (MOUSEEVENTF_XDOWN, MOUSEEVENTF_XUP, XBUTTON2),
            };
            let flags = if down { press } else { release };
            send(&[mouse_input(0, 0, data.into(), flags)]);
        }

        fn scroll(&mut self, dx: f32, dy: f32) {
            let x = wheel_delta(&mut self.scroll.0, dx);
            let y = wheel_delta(&mut self.scroll.1, dy);
            if y != 0 {
                send(&[mouse_input(0, 0, y, MOUSEEVENTF_WHEEL)]);
            }
            if x != 0 {
                send(&[mouse_input(0, 0, x, MOUSEEVENTF_HWHEEL)]);
            }
        }

        fn raw_key(&mut self, usage: HidUsage, action: KeyAction) {
            match raw_key_input(usage, action != KeyAction::Up) {
                Some(input) => send(&[input]),
                None => log::debug!("no scancode for {usage:?}"),
            }
        }

        fn key_sym(&mut self, keysym: u32, action: KeyAction, shortcut: bool) {
            if action == KeyAction::Up {
                if let Some((vk, extended)) = self.keys.remove(&keysym) {
                    send(&[key_event(vk, extended, false)]);
                }
                return;
            }
            let held = self.keys.get(&keysym).copied();
            if let Some((vk, extended)) = held.or_else(|| find_key(keysym, shortcut)) {
                self.keys.insert(keysym, (vk, extended));
                send(&[key_event(vk, extended, true)]);
            } else if let Some(c) = keysym_to_char(keysym).filter(|c| !c.is_control()) {
                self.text(c.encode_utf8(&mut [0; 4]));
            }
        }

        fn text(&mut self, text: &str) {
            let inputs: Vec<INPUT> = text
                .encode_utf16()
                .flat_map(|unit| {
                    [KEYEVENTF_UNICODE, KEYEVENTF_UNICODE | KEYEVENTF_KEYUP]
                        .map(|flags| key_input(VIRTUAL_KEY(0), unit, flags))
                })
                .collect();
            send(&inputs);
        }

        fn wake_display(&mut self) {
            unsafe { SetThreadExecutionState(ES_DISPLAY_REQUIRED | ES_SYSTEM_REQUIRED) };
            send(&[mouse_input(0, 0, 0, MOUSEEVENTF_MOVE)]);
        }
    }

    /// By scancode, which is what games read and what leaves the layout to the host.
    pub(super) fn raw_key_input(usage: HidUsage, down: bool) -> Option<INPUT> {
        let (scancode, extended) = hid_to_win_scancode(usage)?;
        // These two share scancode 0x45, which `SendInput` takes for the wrong one.
        let (vk, mut flags) = match usage {
            HidUsage::NUM_LOCK => (VK_NUMLOCK, KEYBD_EVENT_FLAGS(0)),
            HidUsage::PAUSE => (VK_PAUSE, KEYBD_EVENT_FLAGS(0)),
            _ => (VIRTUAL_KEY(0), KEYEVENTF_SCANCODE),
        };
        if extended {
            flags |= KEYEVENTF_EXTENDEDKEY;
        }
        if !down {
            flags |= KEYEVENTF_KEYUP;
        }
        Some(key_input(vk, scancode, flags))
    }

    /// Whole notches only: Windows Settings and many older apps drop anything smaller.
    pub(super) fn wheel_delta(steps: &mut Steps, notches: f32) -> i32 {
        steps.add(notches.into()) * WHEEL_DELTA as i32
    }

    /// The key to press for a keysym, and its extended flag. `None` for characters to type.
    pub(super) fn find_key(keysym: u32, shortcut: bool) -> Option<(VIRTUAL_KEY, bool)> {
        if let Some(vk) = modifier(keysym).or_else(|| named(keysym)) {
            return Some((vk, extended(keysym, vk)));
        }
        let c = keysym_to_char(keysym).filter(|_| shortcut)?;
        // Shortcuts go by these key codes even on layouts without Latin letters.
        if c.is_ascii_alphanumeric() {
            return Some((VIRTUAL_KEY(c.to_ascii_uppercase() as u16), false));
        }
        let unit = u16::try_from(u32::from(c)).ok()?;
        // The low byte is the key, the high byte the modifiers, which stay as they are held.
        let found = unsafe { VkKeyScanExW(unit, layout()) };
        (found != -1).then_some((VIRTUAL_KEY(found as u16 & 0xff), false))
    }
}

#[cfg(target_os = "macos")]
mod platform {
    use super::*;
    use crate::follow::cursor;
    use crate::mac::ffi::*;
    use crate::mac::input::{keysym_to_char, modifier, named, read_layout};
    use iris_proto::hid::hid_to_macos_keycode;
    use std::collections::HashMap;
    use std::ptr::null_mut;
    use std::time::{Duration, Instant};

    /// What clients take for a notch when they scroll by pixels.
    const PIXELS_PER_NOTCH: f64 = 40.0;
    const LINES_PER_NOTCH: i32 = 3;
    const DOUBLE_CLICK: Duration = Duration::from_millis(500);

    /// Injects with `CGEventPost`, which needs the Accessibility permission.
    pub struct NativeInputInjector {
        modifiers: MacModifiers,
        /// The keycode each held keysym pressed: the layout may change meanwhile.
        keys: HashMap<u32, u16>,
        buttons: Vec<MouseButton>,
        /// Where the client last pointed. `None` once the pointer has moved by itself.
        at: Option<CGPoint>,
        last_press: Option<(Instant, CGPoint, MouseButton)>,
        clicks: i64,
        scroll: (Steps, Steps),
        /// Keycode, Shift and Option by character, and when they were looked up.
        layout: HashMap<char, (u16, bool, bool)>,
        layout_read: Option<Instant>,
    }

    impl NativeInputInjector {
        pub fn new() -> Result<Self, String> {
            if !unsafe { AXIsProcessTrusted() } {
                crate::mac::prompt_accessibility();
                log::warn!(
                    "input is ignored until this program is allowed in System Settings > \
                     Privacy & Security > Accessibility"
                );
            }
            Ok(Self {
                modifiers: MacModifiers::default(),
                keys: HashMap::new(),
                buttons: Vec::new(),
                at: None,
                last_press: None,
                clicks: 1,
                scroll: Default::default(),
                layout: HashMap::new(),
                layout_read: None,
            })
        }

        fn position(&self) -> CGPoint {
            self.at.or_else(cursor).unwrap_or_default()
        }

        fn mouse(&self, kind: u32, button: u32, at: CGPoint, (dx, dy): (i32, i32)) {
            unsafe {
                let e = CGEventCreateMouseEvent(null_mut(), kind, at, button);
                if e.is_null() {
                    return;
                }
                if kind != kCGEventMouseMoved {
                    CGEventSetIntegerValueField(e, kCGMouseEventClickState, self.clicks);
                }
                CGEventSetIntegerValueField(e, kCGMouseEventButtonNumber, button.into());
                CGEventSetIntegerValueField(e, kCGMouseEventDeltaX, dx.into());
                CGEventSetIntegerValueField(e, kCGMouseEventDeltaY, dy.into());
                post(e, self.modifiers.flags());
            }
        }

        /// Moving with a button held is a drag of that button.
        fn moved(&self, at: CGPoint, delta: (i32, i32)) {
            let (kind, button) = match self.buttons.first() {
                None => (kCGEventMouseMoved, 0),
                Some(MouseButton::Left) => (kCGEventLeftMouseDragged, 0),
                Some(MouseButton::Right) => (kCGEventRightMouseDragged, 1),
                Some(&other) => (kCGEventOtherMouseDragged, number(other)),
            };
            self.mouse(kind, button, at, delta);
        }

        fn key(&mut self, keycode: u16, action: KeyAction) {
            let is_modifier = self.modifiers.update(keycode, action);
            if is_modifier && action == KeyAction::Repeat {
                return;
            }
            unsafe {
                let down = action != KeyAction::Up;
                let e = CGEventCreateKeyboardEvent(null_mut(), keycode, down);
                if e.is_null() {
                    return;
                }
                if is_modifier {
                    CGEventSetType(e, kCGEventFlagsChanged);
                }
                if action == KeyAction::Repeat {
                    CGEventSetIntegerValueField(e, kCGKeyboardEventAutorepeat, 1);
                }
                post(e, self.modifiers.flags() | MacModifiers::own_flags(keycode));
            }
        }

        /// The key that types a character, and whether it needs Shift and Option.
        fn key_for(&mut self, c: char) -> Option<(u16, bool, bool)> {
            // Again from time to time, because the layout can be switched.
            if self
                .layout_read
                .is_none_or(|at| at.elapsed() > Duration::from_secs(3))
            {
                // The layout can only be read on the main thread, which is asked but not waited
                // for long: a host without a user interface never serves its queue.
                let (sender, layout) = mpsc::channel();
                dispatch2::DispatchQueue::main().exec_async(move || {
                    let _ = sender.send(unsafe { read_layout() });
                });
                if let Ok(Some(layout)) = layout.recv_timeout(Duration::from_millis(100)) {
                    self.layout = layout;
                }
                self.layout_read = Some(Instant::now());
            }
            if let Some(&key) = self.layout.get(&c) {
                return Some(key);
            }
            // On a Latin layout that lacks the character, the US key would type another one.
            if self.layout.contains_key(&'a') {
                return None;
            }
            us_keycode_with_shift(c).map(|(keycode, shift)| (keycode, shift, false))
        }
    }

    impl InputInjector for NativeInputInjector {
        fn move_to(&mut self, display: &DisplayInfo, x: f32, y: f32) {
            let (x, y) = global_point(display, x, y);
            let from = self.position();
            let at = CGPoint { x, y };
            self.at = Some(at);
            self.moved(at, ((x - from.x) as i32, (y - from.y) as i32));
        }

        fn move_by(&mut self, dx: i32, dy: i32) {
            let from = self.position();
            self.at = None;
            let to = CGPoint {
                x: from.x + f64::from(dx),
                y: from.y + f64::from(dy),
            };
            self.moved(on_screen(from, to), (dx, dy));
        }

        fn button(&mut self, button: MouseButton, down: bool) {
            let at = self.position();
            self.buttons.retain(|b| *b != button);
            if down {
                self.buttons.push(button);
                // Programs learn of double and triple clicks from the count on the event.
                let again = self.last_press.is_some_and(|(when, place, last)| {
                    last == button
                        && when.elapsed() < DOUBLE_CLICK
                        && (place.x - at.x).abs() < 4.0
                        && (place.y - at.y).abs() < 4.0
                });
                self.clicks = if again { self.clicks % 3 + 1 } else { 1 };
                self.last_press = Some((Instant::now(), at, button));
            }
            let (press, release) = match button {
                MouseButton::Left => (kCGEventLeftMouseDown, kCGEventLeftMouseUp),
                MouseButton::Right => (kCGEventRightMouseDown, kCGEventRightMouseUp),
                _ => (kCGEventOtherMouseDown, kCGEventOtherMouseUp),
            };
            let kind = if down { press } else { release };
            self.mouse(kind, number(button), at, (0, 0));
        }

        fn scroll(&mut self, dx: f32, dy: f32) {
            // Whole notches come from a wheel, anything else from a trackpad.
            let precise = dx.fract() != 0.0 || dy.fract() != 0.0;
            // Positive is left and up here.
            let (unit, x, y) = if precise {
                (
                    kCGScrollEventUnitPixel,
                    self.scroll.0.add(f64::from(-dx) * PIXELS_PER_NOTCH),
                    self.scroll.1.add(f64::from(dy) * PIXELS_PER_NOTCH),
                )
            } else {
                (
                    kCGScrollEventUnitLine,
                    -dx as i32 * LINES_PER_NOTCH,
                    dy as i32 * LINES_PER_NOTCH,
                )
            };
            if (x, y) == (0, 0) {
                return;
            }
            unsafe {
                let e = CGEventCreateScrollWheelEvent2(null_mut(), unit, 2, y, x, 0);
                if e.is_null() {
                    return;
                }
                if precise {
                    CGEventSetIntegerValueField(e, kCGScrollWheelEventIsContinuous, 1);
                }
                post(e, self.modifiers.flags());
            }
        }

        fn raw_key(&mut self, usage: HidUsage, action: KeyAction) {
            match hid_to_macos_keycode(usage) {
                Some(keycode) => self.key(keycode, action),
                None => log::debug!("no keycode for {usage:?}"),
            }
        }

        fn key_sym(&mut self, keysym: u32, action: KeyAction, shortcut: bool) {
            if let Some(key) = mac_media_key(keysym) {
                return press_media_key(key, action);
            }
            if action == KeyAction::Up {
                if let Some(keycode) = self.keys.remove(&keysym) {
                    self.key(keycode, action);
                }
                return;
            }
            let c = match keysym {
                // The keypad's characters.
                0xffaa..=0xffb9 => char::from_u32(keysym - 0xff80),
                _ => keysym_to_char(keysym).filter(|c| !c.is_control()),
            };
            let keycode = match self.keys.get(&keysym) {
                Some(&held) => Some(held),
                None if keysym == 0xffe5 => Some(MacModifiers::CAPS_LOCK),
                None => modifier(keysym)
                    .map(|(keycode, _)| keycode)
                    .or_else(|| named(keysym))
                    .or_else(|| Some(self.key_for(c.filter(|_| shortcut)?)?.0)),
            };
            if let Some(keycode) = keycode {
                self.keys.insert(keysym, keycode);
                self.key(keycode, action);
            } else if let Some(c) = c {
                self.text(c.encode_utf8(&mut [0; 4]));
            }
        }

        fn text(&mut self, text: &str) {
            // The lock screen's password field ignores Unicode strings and takes only real keys.
            let locked = crate::mac::screen_locked();
            for c in text.chars() {
                let key = if locked { self.key_for(c) } else { None };
                let (keycode, shift, option) = key.unwrap_or_default();
                // The character decides these, not the modifiers that are held.
                let flags = [(shift, 0x38), (option, 0x3A)]
                    .into_iter()
                    .filter_map(|(on, modifier)| MacModifiers::flag(modifier).filter(|_| on))
                    .fold(0, |all, flag| all | flag);
                let mut units = [0; 2];
                let units = c.encode_utf16(&mut units);
                for down in [true, false] {
                    unsafe {
                        let e = CGEventCreateKeyboardEvent(null_mut(), keycode, down);
                        if e.is_null() {
                            return;
                        }
                        if key.is_none() {
                            CGEventKeyboardSetUnicodeString(e, units.len(), units.as_ptr());
                        }
                        post(e, flags);
                    }
                }
            }
        }

        fn wake_display(&mut self) {
            crate::mac::wake_display();
        }
    }

    /// These have no keycode. Keyboards send them as system events, which only AppKit can make.
    fn press_media_key(key: isize, action: KeyAction) {
        use objc2_app_kit::{NSEvent, NSEventModifierFlags, NSEventType};
        /// `NX_SUBTYPE_AUX_CONTROL_BUTTONS`
        const MEDIA_KEYS: i16 = 8;
        // `NX_KEYDOWN` and `NX_KEYUP`, and whether it repeats.
        let state = match action {
            KeyAction::Down => 0xA00,
            KeyAction::Repeat => 0xA01,
            KeyAction::Up => 0xB00,
        };
        crate::mac::wake_display();
        objc2::rc::autoreleasepool(|_| {
            let event = NSEvent::otherEventWithType_location_modifierFlags_timestamp_windowNumber_context_subtype_data1_data2(
                NSEventType::SystemDefined,
                Default::default(),
                NSEventModifierFlags(state as usize & 0xF00),
                0.0,
                0,
                None,
                MEDIA_KEYS,
                (key << 16) | state,
                -1,
            );
            if let Some(event) = event.and_then(|event| event.CGEvent()) {
                let event: *const _ = &*event;
                let event = event.cast_mut().cast();
                unsafe {
                    CGEventSetIntegerValueField(event, kCGEventSourceUserData, IRIS_EVENT);
                    CGEventPost(kCGHIDEventTap, event);
                }
            }
        });
    }

    /// Posts and frees an event with exactly these modifier flags.
    unsafe fn post(event: CGEventRef, flags: u64) {
        // The lock screen doesn't take a typed password until the display is awake.
        crate::mac::wake_display();
        CGEventSetFlags(event, flags | NX_NONCOALSESCEDMASK);
        CGEventSetIntegerValueField(event, kCGEventSourceUserData, IRIS_EVENT);
        CGEventPost(kCGHIDEventTap, event);
        CFRelease(event);
    }

    fn number(button: MouseButton) -> u32 {
        match button {
            MouseButton::Left => 0,
            MouseButton::Right => 1,
            MouseButton::Middle => 2,
            MouseButton::Back => 3,
            MouseButton::Forward => 4,
        }
    }

    /// Keeps a move from leaving all displays, by stopping at the edge of the one it began on.
    fn on_screen(from: CGPoint, to: CGPoint) -> CGPoint {
        let display_at = |point| {
            let (mut id, mut count) = (0, 0);
            let status = unsafe { CGGetDisplaysWithPoint(point, 1, &mut id, &mut count) };
            (status == 0 && count > 0).then_some(id)
        };
        if display_at(to).is_some() {
            return to;
        }
        let Some(display) = display_at(from) else {
            return from;
        };
        let CGRect { origin, size } = unsafe { CGDisplayBounds(display) };
        CGPoint {
            x: to.x.min(origin.x + size.width - 1.0).max(origin.x),
            y: to.y.min(origin.y + size.height - 1.0).max(origin.y),
        }
    }
}

#[cfg(not(any(target_os = "windows", target_os = "macos")))]
mod platform {
    use super::*;

    /// Cannot be made on this OS.
    pub enum NativeInputInjector {}

    impl NativeInputInjector {
        pub fn new() -> Result<Self, String> {
            Err("input is not supported on this OS".into())
        }
    }

    impl InputInjector for NativeInputInjector {
        fn move_to(&mut self, _: &DisplayInfo, _: f32, _: f32) {
            match *self {}
        }
        fn move_by(&mut self, _: i32, _: i32) {
            match *self {}
        }
        fn button(&mut self, _: MouseButton, _: bool) {
            match *self {}
        }
        fn scroll(&mut self, _: f32, _: f32) {
            match *self {}
        }
        fn raw_key(&mut self, _: HidUsage, _: KeyAction) {
            match *self {}
        }
        fn key_sym(&mut self, _: u32, _: KeyAction, _: bool) {
            match *self {}
        }
        fn text(&mut self, _: &str) {
            match *self {}
        }
        fn wake_display(&mut self) {
            match *self {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::KeyAction::{Down, Repeat, Up};
    use super::*;
    use iris_proto::hid::hid_to_macos_keycode;

    fn display(x: i32, y: i32, width: u32, height: u32) -> DisplayInfo {
        DisplayInfo {
            id: "d".into(),
            name: "d".into(),
            x,
            y,
            width,
            height,
            scale_factor: 1.0,
            is_primary: (x, y) == (0, 0),
        }
    }

    /// The pixel Windows puts the pointer on.
    fn pixel(desktop: VirtualDesktop, (x, y): (i32, i32)) -> (i64, i64) {
        assert!((0..=65535).contains(&x) && (0..=65535).contains(&y));
        let along = |start: i32, size: i32, n: i32| {
            i64::from(start) + i64::from(n) * i64::from(size) / 65536
        };
        (
            along(desktop.x, desktop.width, x),
            along(desktop.y, desktop.height, y),
        )
    }

    #[test]
    fn positions_land_on_their_display_wherever_it_is() {
        // One to the left and higher up, the primary one, and one to the right.
        let desktop = VirtualDesktop {
            x: -2560,
            y: -300,
            width: 2560 + 1920 + 3840,
            height: 300 + 2160,
        };
        for d in [
            display(0, 0, 1920, 1080),
            display(1920, 0, 3840, 2160),
            display(-2560, -300, 2560, 1440),
        ] {
            let (x, y) = (i64::from(d.x), i64::from(d.y));
            let (w, h) = (i64::from(d.width), i64::from(d.height));
            for (at, expected) in [
                ((0.0, 0.0), (x, y)),
                ((0.5, 0.5), (x + w / 2, y + h / 2)),
                ((1.0, 1.0), (x + w - 1, y + h - 1)),
                ((-3.0, 7.0), (x, y + h - 1)),
            ] {
                let point = global_point(&d, at.0, at.1);
                assert_eq!(point, (expected.0 as f64, expected.1 as f64));
                assert_eq!(pixel(desktop, desktop.normalize(point)), expected);
            }
        }
    }

    #[test]
    fn every_pixel_can_be_hit() {
        let desktop = VirtualDesktop {
            x: -1366,
            y: 0,
            width: 1366 + 3840,
            height: 2160,
        };
        for x in -1366..3840 {
            let hit = pixel(desktop, desktop.normalize((f64::from(x), 0.0)));
            assert_eq!(hit, (i64::from(x), 0));
        }
    }

    #[test]
    fn hidpi_scale_does_not_move_the_pointer() {
        let mut retina = display(-1512, 0, 1512, 982);
        retina.scale_factor = 2.0;
        assert_eq!(global_point(&retina, 0.25, 0.5), (-1134.0, 491.0));
    }

    fn key(hid_usage: HidUsage, down: bool) -> InputEvent {
        InputEvent::RawKey { hid_usage, down }
    }

    fn sym(keysym: u32, down: bool) -> InputEvent {
        InputEvent::KeySym { keysym, down }
    }

    fn apply(events: impl IntoIterator<Item = InputEvent>) -> Vec<Injected> {
        let mock = MockInputInjector::default();
        let mut input = HeldInput::new(mock.clone());
        for event in events {
            input.apply(event, None);
        }
        let injected = mock.take();
        std::mem::forget(input);
        injected
    }

    #[test]
    fn everything_held_is_released_once() {
        let mock = MockInputInjector::default();
        let mut input = HeldInput::new(mock.clone());
        let button = |button, down| InputEvent::MouseButton { button, down };
        for event in [
            key(HidUsage::LEFT_SHIFT, true),
            key(HidUsage::W, true),
            key(HidUsage::W, true),
            key(HidUsage::A, true),
            key(HidUsage::A, false),
            button(MouseButton::Right, true),
            button(MouseButton::Right, true),
            button(MouseButton::Left, true),
            button(MouseButton::Left, false),
            sym(0xffe3, true),
        ] {
            input.apply(event, None);
        }
        mock.take();

        input.apply(InputEvent::ReleaseAllKeys, None);
        let released = [
            Injected::KeySym {
                keysym: 0xffe3,
                action: Up,
                shortcut: false,
            },
            Injected::Button(MouseButton::Right, false),
            Injected::RawKey(HidUsage::W, Up),
            Injected::RawKey(HidUsage::LEFT_SHIFT, Up),
        ];
        assert_eq!(mock.take(), released);

        // Nothing is left for a second time, nor for releases that arrive late.
        input.apply(InputEvent::ReleaseAllKeys, None);
        input.apply(key(HidUsage::W, false), None);
        input.apply(button(MouseButton::Right, false), None);
        assert_eq!(mock.take(), []);

        input.apply(key(HidUsage::W, true), None);
        drop(input);
        let pressed_and_dropped = [
            Injected::RawKey(HidUsage::W, Down),
            Injected::RawKey(HidUsage::W, Up),
        ];
        assert_eq!(mock.take(), pressed_and_dropped);
    }

    #[test]
    fn held_keys_repeat_and_held_buttons_do_not() {
        let press = InputEvent::MouseButton {
            button: MouseButton::Left,
            down: true,
        };
        assert_eq!(
            apply([
                key(HidUsage::W, true),
                key(HidUsage::W, true),
                press.clone(),
                press
            ]),
            [
                Injected::RawKey(HidUsage::W, Down),
                Injected::RawKey(HidUsage::W, Repeat),
                Injected::Button(MouseButton::Left, true),
            ]
        );
    }

    #[test]
    fn characters_are_shortcuts_only_with_a_command_modifier() {
        let shortcut = |held: InputEvent| match apply([held, sym('c' as u32, true)]).pop() {
            Some(Injected::KeySym { shortcut, .. }) => shortcut,
            other => panic!("{other:?}"),
        };
        for held in [
            sym(0xffe3, true),
            sym(0xffe9, true),
            sym(0xffeb, true),
            key(HidUsage::LEFT_CTRL, true),
            key(HidUsage::RIGHT_META, true),
        ] {
            assert!(shortcut(held.clone()), "{held:?}");
        }
        for held in [
            sym(0xffe1, true),
            sym(KEYSYM_LEVEL3_SHIFT, true),
            key(HidUsage::LEFT_SHIFT, true),
            sym(0xffe3, false),
        ] {
            assert!(!shortcut(held.clone()), "{held:?}");
        }
    }

    #[test]
    fn line_breaks_and_tabs_in_text_are_keys() {
        let tap = |keysym| {
            [Down, Up].map(|action| Injected::KeySym {
                keysym,
                action,
                shortcut: false,
            })
        };
        let text = |text: &str| vec![Injected::Text(text.into())];
        let injected = apply([InputEvent::TextInput {
            text: "olá\r\n\tç\n\nx".into(),
        }]);
        let expected = [
            text("olá"),
            tap(KEYSYM_RETURN).into(),
            tap(KEYSYM_TAB).into(),
            text("ç"),
            tap(KEYSYM_RETURN).into(),
            tap(KEYSYM_RETURN).into(),
            text("x"),
        ];
        assert_eq!(injected, expected.concat());
    }

    #[test]
    fn slow_scrolling_adds_up() {
        let mut steps = Steps::default();
        let sent: Vec<i32> = (0..6).map(|_| steps.add(0.4)).collect();
        assert_eq!(sent, [0, 0, 1, 0, 1, 0]);
    }

    #[test]
    fn turning_around_drops_what_was_left() {
        let mut steps = Steps::default();
        assert_eq!(steps.add(0.9), 0);
        assert_eq!(steps.add(-0.6), 0);
        assert_eq!(steps.add(0.0), 0);
        assert_eq!(steps.add(-0.6), -1);
        assert_eq!(steps.add(1.0), 1);
    }

    /// Against the `kVK_ANSI_*` codes of Carbon's Events.h.
    #[test]
    fn us_characters_have_their_macos_keys() {
        for (keycode, plain, shifted) in [
            (0x00, 'a', 'A'),
            (0x0B, 'b', 'B'),
            (0x08, 'c', 'C'),
            (0x02, 'd', 'D'),
            (0x0E, 'e', 'E'),
            (0x03, 'f', 'F'),
            (0x05, 'g', 'G'),
            (0x04, 'h', 'H'),
            (0x22, 'i', 'I'),
            (0x26, 'j', 'J'),
            (0x28, 'k', 'K'),
            (0x25, 'l', 'L'),
            (0x2E, 'm', 'M'),
            (0x2D, 'n', 'N'),
            (0x1F, 'o', 'O'),
            (0x23, 'p', 'P'),
            (0x0C, 'q', 'Q'),
            (0x0F, 'r', 'R'),
            (0x01, 's', 'S'),
            (0x11, 't', 'T'),
            (0x20, 'u', 'U'),
            (0x09, 'v', 'V'),
            (0x0D, 'w', 'W'),
            (0x07, 'x', 'X'),
            (0x10, 'y', 'Y'),
            (0x06, 'z', 'Z'),
            (0x12, '1', '!'),
            (0x13, '2', '@'),
            (0x14, '3', '#'),
            (0x15, '4', '$'),
            (0x17, '5', '%'),
            (0x16, '6', '^'),
            (0x1A, '7', '&'),
            (0x1C, '8', '*'),
            (0x19, '9', '('),
            (0x1D, '0', ')'),
            (0x1B, '-', '_'),
            (0x18, '=', '+'),
            (0x21, '[', '{'),
            (0x1E, ']', '}'),
            (0x2A, '\\', '|'),
            (0x29, ';', ':'),
            (0x27, '\'', '"'),
            (0x32, '`', '~'),
            (0x2B, ',', '<'),
            (0x2F, '.', '>'),
            (0x2C, '/', '?'),
        ] {
            let found = [plain, shifted].map(us_keycode_with_shift);
            assert_eq!(found, [Some((keycode, false)), Some((keycode, true))]);
        }
        assert_eq!(us_keycode_with_shift(' '), Some((0x31, false)));
    }

    #[test]
    fn other_characters_have_no_us_key() {
        for c in ['ç', 'Á', '€', 'я', '\u{a0}', '🔑', '\n', '\t', '\0', '\x7f'] {
            assert_eq!(us_keycode_with_shift(c), None, "{c:?}");
        }
    }

    #[test]
    fn macos_flags_follow_the_held_modifiers() {
        const SHIFT: u64 = 0x02_0000;
        const COMMAND: u64 = 0x10_0000;
        const GENERIC: u64 = 0xFF_0000;
        let mut modifiers = MacModifiers::default();
        let mut press = |usage, action| {
            let keycode = hid_to_macos_keycode(usage).unwrap();
            let is_modifier = modifiers.update(keycode, action);
            (is_modifier, modifiers.flags() & GENERIC)
        };
        assert_eq!(press(HidUsage::LEFT_META, Down), (true, COMMAND));
        assert_eq!(press(HidUsage::TAB, Down), (false, COMMAND));
        assert_eq!(press(HidUsage::LEFT_SHIFT, Down), (true, COMMAND | SHIFT));
        assert_eq!(press(HidUsage::LEFT_META, Up), (true, SHIFT));
        // The other Shift is still down after one of them goes up.
        assert_eq!(press(HidUsage::RIGHT_SHIFT, Down), (true, SHIFT));
        assert_eq!(press(HidUsage::LEFT_SHIFT, Up), (true, SHIFT));
        assert_eq!(press(HidUsage::RIGHT_SHIFT, Up), (true, 0));
        for (usage, flag) in [
            (HidUsage::LEFT_CTRL, 0x04_0000),
            (HidUsage::RIGHT_CTRL, 0x04_0000),
            (HidUsage::LEFT_ALT, 0x08_0000),
            (HidUsage::RIGHT_ALT, 0x08_0000),
            (HidUsage::RIGHT_META, COMMAND),
        ] {
            assert_eq!(press(usage, Down), (true, flag));
            assert_eq!(press(usage, Repeat), (true, flag));
            assert_eq!(press(usage, Up), (true, 0));
        }
        // Caps Lock stays on until it is pressed again.
        for (action, flag) in [(Down, 0x01_0000), (Repeat, 0x01_0000), (Up, 0x01_0000)] {
            assert_eq!(press(HidUsage::CAPS_LOCK, action), (true, flag));
        }
        assert_eq!(press(HidUsage::CAPS_LOCK, Down), (true, 0));
    }

    /// Keysyms press the same modifier keys as physical ones, so the same flags follow.
    #[cfg(target_os = "macos")]
    #[test]
    fn modifier_keysyms_have_flags() {
        for keysym in (0xffe1..=0xffe4).chain(0xffe7..=0xffec) {
            let (keycode, flag) = crate::mac::input::modifier(keysym).unwrap();
            assert_eq!(MacModifiers::flag(keycode), Some(flag), "{keysym:#x}");
        }
    }

    #[test]
    fn macos_keys_carry_the_flags_of_their_kind() {
        let flags = |usage| MacModifiers::own_flags(hid_to_macos_keycode(usage).unwrap());
        assert_eq!(flags(HidUsage::ARROW_LEFT), 0xA0_0000);
        for usage in 0x3A..=0x45 {
            assert_eq!(flags(HidUsage(usage)), 0x80_0000, "F{}", usage - 0x39);
        }
        for usage in (0x68..=0x6F).chain(0x49..=0x4E) {
            assert_eq!(flags(HidUsage(usage)), 0x80_0000, "{usage:#x}");
        }
        for usage in (0x53..=0x63).chain([0x67]) {
            assert_eq!(flags(HidUsage(usage)), 0x20_0000, "{usage:#x}");
        }
        for usage in (0x04..=0x39).chain([0x64, 0x65, 0x85, 0x87, 0x89]) {
            let flags = hid_to_macos_keycode(HidUsage(usage)).map(MacModifiers::own_flags);
            assert!(matches!(flags, None | Some(0)), "{usage:#x}");
        }
    }

    #[cfg(windows)]
    mod windows {
        use super::super::platform::{find_key, raw_key_input, wheel_delta};
        use super::*;
        use crate::displays::{list_displays, PhysicalPixels};
        use ::windows::Win32::Foundation::POINT;
        use ::windows::Win32::UI::Input::KeyboardAndMouse::*;
        use ::windows::Win32::UI::WindowsAndMessaging::{GetCursorPos, SetCursorPos};

        #[test]
        fn raw_keys_are_scancodes() {
            let sent = |usage, down| {
                let key = unsafe { raw_key_input(usage, down)?.Anonymous.ki };
                Some((key.wVk, key.wScan, key.dwFlags))
            };
            let none = VIRTUAL_KEY(0);
            let (scan, up) = (KEYEVENTF_SCANCODE, KEYEVENTF_KEYUP);
            let extended = scan | KEYEVENTF_EXTENDEDKEY;
            for (usage, scancode, flags) in [
                (HidUsage::W, 0x11, scan),
                (HidUsage::LEFT_SHIFT, 0x2A, scan),
                (HidUsage::RIGHT_SHIFT, 0x36, scan),
                (HidUsage::NON_US_BACKSLASH, 0x56, scan),
                (HidUsage::INTERNATIONAL_1, 0x73, scan),
                (HidUsage::KP_COMMA, 0x7E, scan),
                (HidUsage::RIGHT_CTRL, 0x1D, extended),
                (HidUsage::ARROW_UP, 0x48, extended),
                (HidUsage::NUMPAD_ENTER, 0x1C, extended),
                (HidUsage::LEFT_META, 0x5B, extended),
            ] {
                assert_eq!(sent(usage, true), Some((none, scancode, flags)));
                assert_eq!(sent(usage, false), Some((none, scancode, flags | up)));
            }
            let num_lock = (VK_NUMLOCK, 0x45, KEYEVENTF_EXTENDEDKEY);
            assert_eq!(sent(HidUsage::NUM_LOCK, true), Some(num_lock));
            let pause = (VK_PAUSE, 0x45, KEYBD_EVENT_FLAGS(0));
            assert_eq!(sent(HidUsage::PAUSE, true), Some(pause));
            assert_eq!(sent(HidUsage(0), true), None);
        }

        #[test]
        fn keysyms_press_keys_only_when_they_type_nothing_or_are_shortcuts() {
            assert_eq!(find_key(0xff51, false), Some((VK_LEFT, true)));
            assert_eq!(find_key(0xffe3, false), Some((VK_LCONTROL, false)));
            assert_eq!(find_key('c' as u32, true), Some((VK_C, false)));
            assert_eq!(find_key('c' as u32, false), None);
            assert_eq!(find_key(0x0100_20ac, false), None);
        }

        #[test]
        fn the_wheel_turns_by_whole_notches() {
            let mut steps = Steps::default();
            let sent = [0.4, 0.4, 0.4].map(|notches| wheel_delta(&mut steps, notches));
            assert_eq!(sent, [0, 0, 120]);
            assert!((steps.0 - 0.2).abs() < 1e-6);
            assert_eq!(wheel_delta(&mut steps, -2.0), -240);
        }

        /// Moves the real pointer for a moment, and presses F24, which nothing uses.
        #[test]
        #[ignore = "needs a desktop that is not locked, with nobody at the mouse"]
        fn reaches_the_real_desktop() {
            let _dpi = PhysicalPixels::enter();
            let cursor = || {
                let mut at = POINT::default();
                unsafe { GetCursorPos(&mut at) }.unwrap();
                (at.x, at.y)
            };
            let before = cursor();
            let mut input = HeldInput::new(NativeInputInjector::new().unwrap());
            let mut landed = Vec::new();
            for d in list_displays().unwrap() {
                for (x, y) in [(0.0, 0.0), (0.5, 0.5), (1.0, 1.0)] {
                    let display_gen = 0;
                    input.apply(InputEvent::MouseMoveAbs { x, y, display_gen }, Some(&d));
                    let (x, y) = global_point(&d, x, y);
                    landed.push((cursor(), (x as i32, y as i32)));
                }
            }
            unsafe { SetCursorPos(before.0, before.1) }.unwrap();

            let held = || unsafe { GetAsyncKeyState(VK_F24.0.into()) } < 0;
            input.apply(key(HidUsage::F24, true), None);
            let pressed = held();
            input.apply(InputEvent::ReleaseAllKeys, None);
            assert!(pressed && !held());
            println!("{landed:?}");
            assert!(!landed.is_empty());
            for (actual, expected) in landed {
                assert_eq!(actual, expected);
            }
        }
    }
}
