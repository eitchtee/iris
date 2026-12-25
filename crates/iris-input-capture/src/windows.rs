//! Windows backend: low-level keyboard hook, Raw Input and cursor clipping.

use std::cell::{Cell, OnceCell};
use std::ffi::c_void;
use std::mem::size_of;
use std::sync::mpsc::{channel, sync_channel, Receiver, RecvTimeoutError, Sender, SyncSender};
use std::thread::{Builder, JoinHandle};
use std::time::{Duration, Instant};

use ::windows::core::{w, Error, Owned};
use ::windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use ::windows::Win32::Graphics::Gdi::ClientToScreen;
use ::windows::Win32::System::LibraryLoader::GetModuleHandleW;
use ::windows::Win32::System::Threading::{AttachThreadInput, GetCurrentThreadId};
use ::windows::Win32::UI::Input::KeyboardAndMouse::{GetAsyncKeyState, VK_PACKET};
use ::windows::Win32::UI::Input::*;
use ::windows::Win32::UI::WindowsAndMessaging::*;
use iris_proto::hid::{win_scancode_to_hid, HidUsage};

use crate::state::Verdict;
use crate::worker::{lock, service, Shared, SyncRequest};
use crate::{CaptureError, CapturedEvent, WindowHandle};

const WM_SYNC: u32 = WM_APP;
const USAGE_MOUSE: u16 = 0x02;
const USAGE_KEYBOARD: u16 = 0x06;
/// Raw Input reports a key this long after the hook last ran: Windows has dropped the hook.
const HOOK_SILENCE: Duration = Duration::from_millis(500);
/// How often the clip is renewed, because Windows drops it on focus and display changes.
const CLIP_INTERVAL: Duration = Duration::from_millis(250);

thread_local! {
    /// Hook procedures take no user data, so the worker thread keeps it here.
    static HOOK: OnceCell<HookContext> = const { OnceCell::new() };
}

struct HookContext {
    shared: Shared,
    waker: Waker,
    last_call: Cell<Option<Instant>>,
}

/// Wakes the worker through its message-only window.
#[derive(Clone, Copy)]
pub(crate) struct Waker(isize);

impl Waker {
    pub fn wake(&self) {
        // SAFETY: posting to a window that is gone just fails.
        let _ = unsafe { PostMessageW(Some(hwnd(self.0)), WM_SYNC, WPARAM(0), LPARAM(0)) };
    }
}

fn hwnd(handle: isize) -> HWND {
    HWND(handle as *mut c_void)
}

pub(crate) fn run(
    shared: Shared,
    requests: Receiver<SyncRequest>,
    ready: SyncSender<Result<Waker, CaptureError>>,
) {
    let window = match MessageWindow::new() {
        Ok(window) => window,
        Err(error) => {
            let _ = ready.send(Err(error.into()));
            return;
        }
    };
    let waker = Waker(window.0 .0 as isize);
    HOOK.with(|hook| {
        hook.get_or_init(|| HookContext {
            shared: shared.clone(),
            waker,
            last_call: Cell::new(None),
        });
    });
    // Declared after `window` so that hooks and locks go first, also on unwind.
    let mut session = Session {
        window: WindowHandle::None,
        shared,
        target: window.0,
        pointer_lock: None,
        raw_mouse: None,
        raw_keyboard: None,
        hook: None,
    };
    let _ = ready.send(Ok(waker));

    let mut message = MSG::default();
    // SAFETY: plain message loop on this thread's own queue.
    while unsafe { GetMessageW(&mut message, None, 0, 0) }.0 > 0 {
        match message.message {
            WM_SYNC if service(&requests, &mut session).is_break() => return,
            WM_INPUT => session.raw_input(HRAWINPUT(message.lParam.0 as *mut c_void)),
            _ => {}
        }
        // Raw Input needs DefWindowProc to free its packet.
        // SAFETY: `message` was filled in by GetMessageW.
        unsafe { DispatchMessageW(&message) };
    }
}

struct MessageWindow(HWND);

impl MessageWindow {
    fn new() -> Result<Self, Error> {
        // SAFETY: "STATIC" is a system class and all pointers are valid or null.
        unsafe {
            CreateWindowExW(
                WINDOW_EX_STYLE(0),
                w!("STATIC"),
                None,
                WINDOW_STYLE(0),
                0,
                0,
                0,
                0,
                Some(HWND_MESSAGE),
                None,
                None,
                None,
            )
        }
        .map(Self)
    }
}

impl Drop for MessageWindow {
    fn drop(&mut self) {
        // SAFETY: created by this thread and destroyed once.
        let _ = unsafe { DestroyWindow(self.0) };
    }
}

/// Everything the worker holds from the OS. Fields drop in order: pointer first.
pub(crate) struct Session {
    pub window: WindowHandle,
    shared: Shared,
    target: HWND,
    pointer_lock: Option<PointerLock>,
    raw_mouse: Option<RawDevice>,
    raw_keyboard: Option<RawDevice>,
    hook: Option<Owned<HHOOK>>,
}

impl Session {
    pub fn apply(&mut self) -> Result<(), CaptureError> {
        let (capturing, locked, needs_keyboard) = {
            let state = lock(&self.shared);
            (
                state.capturing(),
                state.pointer_locked(),
                state.needs_keyboard(Instant::now()),
            )
        };
        if !locked {
            self.pointer_lock = None;
            self.raw_mouse = None;
        }
        if !capturing {
            self.raw_keyboard = None;
        }
        if !needs_keyboard {
            self.hook = None;
        }

        // The hook comes before the pointer lock, so the escape chord always works.
        if needs_keyboard && self.hook.is_none() {
            self.hook = Some(install_hook()?);
        }
        if capturing && self.raw_keyboard.is_none() {
            self.raw_keyboard = Some(RawDevice::register(USAGE_KEYBOARD, self.target)?);
        }
        if locked {
            let WindowHandle::WindowsHwnd(window) = self.window else {
                self.pointer_lock = None;
                return Err(CaptureError::NoWindow);
            };
            if self.raw_mouse.is_none() {
                self.raw_mouse = Some(RawDevice::register(USAGE_MOUSE, self.target)?);
            }
            if self.pointer_lock.as_ref().map(|lock| lock.window) != Some(window) {
                self.pointer_lock = None;
                self.pointer_lock = Some(PointerLock::new(window)?);
            }
        }
        Ok(())
    }

    fn raw_input(&mut self, handle: HRAWINPUT) {
        let Some(raw) = read_raw_input(handle) else {
            return;
        };
        // SAFETY: `dwType` says which union field the OS filled in.
        unsafe {
            if raw.header.dwType == RIM_TYPEMOUSE.0 {
                self.raw_mouse_input(&raw.data.mouse);
            } else if raw.header.dwType == RIM_TYPEKEYBOARD.0 {
                self.raw_keyboard_input(&raw.data.keyboard);
            }
        }
    }

    fn raw_mouse_input(&mut self, mouse: &RAWMOUSE) {
        let capturing = {
            let mut state = lock(&self.shared);
            mouse_events(mouse, |event| {
                state.mouse(event);
            });
            state.capturing()
        };
        if !capturing {
            let _ = self.apply();
        }
    }

    /// Keys normally come from the hook. Windows silently removes a hook that once answered
    /// too slowly, so a key that only Raw Input saw means the hook must be reinstalled.
    fn raw_keyboard_input(&mut self, keyboard: &RAWKEYBOARD) {
        HOOK.with(|hook| {
            let Some(context) = hook.get() else { return };
            let hook_alive = context
                .last_call
                .get()
                .is_some_and(|last| last.elapsed() < HOOK_SILENCE);
            if hook_alive {
                return;
            }
            self.hook = install_hook().ok();
            if let Some((usage, down)) = raw_key(keyboard) {
                context.key(Some(usage), down, false);
            }
        });
    }
}

fn install_hook() -> Result<Owned<HHOOK>, Error> {
    // SAFETY: `keyboard_hook` has the right signature and lives as long as the process.
    // `Owned` unhooks on drop.
    unsafe {
        let module = GetModuleHandleW(None)?;
        SetWindowsHookExW(WH_KEYBOARD_LL, Some(keyboard_hook), Some(module.into()), 0)
            .map(|hook| Owned::new(hook))
    }
}

unsafe extern "system" fn keyboard_hook(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code == HC_ACTION as i32 {
        // SAFETY: for HC_ACTION, `lparam` points to a KBDLLHOOKSTRUCT valid for this call.
        let info = unsafe { &*(lparam.0 as *const KBDLLHOOKSTRUCT) };
        let verdict = HOOK.try_with(|hook| hook.get().map(|context| context.hook_key(info)));
        if verdict == Ok(Some(Verdict::Suppress)) {
            return LRESULT(1);
        }
    }
    // SAFETY: forwards the arguments unchanged.
    unsafe { CallNextHookEx(None, code, wparam, lparam) }
}

impl HookContext {
    fn hook_key(&self, info: &KBDLLHOOKSTRUCT) -> Verdict {
        self.last_call.set(Some(Instant::now()));
        // Injected text: the scancode field holds a character, not a key.
        if info.vkCode == u32::from(VK_PACKET.0) {
            return Verdict::Pass;
        }
        let usage = u16::try_from(info.scanCode)
            .ok()
            .and_then(|code| win_scancode_to_hid(code, info.flags.contains(LLKHF_EXTENDED)));
        // Suppressed keys never reach the async key state, so this means "pressed locally".
        // SAFETY: no preconditions.
        let already_down = unsafe { GetAsyncKeyState(info.vkCode as i32) } < 0;
        self.key(usage, !info.flags.contains(LLKHF_UP), already_down)
    }

    fn key(&self, usage: Option<HidUsage>, down: bool, already_down: bool) -> Verdict {
        let mut state = lock(&self.shared);
        let verdict = state.key(usage, down, already_down, Instant::now());
        if !state.capturing() {
            // Escaped or draining: let the worker drop what is no longer needed.
            self.waker.wake();
        }
        verdict
    }
}

/// Raw Input registration for one Generic Desktop usage.
struct RawDevice(u16);

impl RawDevice {
    fn register(usage: u16, target: HWND) -> Result<Self, Error> {
        // INPUTSINK: the target is never the foreground window itself.
        register_raw_device(usage, RIDEV_INPUTSINK, target).map(|()| Self(usage))
    }
}

impl Drop for RawDevice {
    fn drop(&mut self) {
        let _ = register_raw_device(self.0, RIDEV_REMOVE, HWND::default());
    }
}

fn register_raw_device(usage: u16, flags: RAWINPUTDEVICE_FLAGS, target: HWND) -> Result<(), Error> {
    let device = RAWINPUTDEVICE {
        usUsagePage: 0x01,
        usUsage: usage,
        dwFlags: flags,
        hwndTarget: target,
    };
    // SAFETY: the size matches the element type.
    unsafe { RegisterRawInputDevices(&[device], size_of::<RAWINPUTDEVICE>() as u32) }
}

fn read_raw_input(handle: HRAWINPUT) -> Option<RAWINPUT> {
    let mut raw = RAWINPUT::default();
    let mut size = size_of::<RAWINPUT>() as u32;
    // SAFETY: `size` is the size of the buffer; mouse and keyboard packets always fit.
    let copied = unsafe {
        GetRawInputData(
            handle,
            RID_INPUT,
            Some((&raw mut raw).cast()),
            &mut size,
            size_of::<RAWINPUTHEADER>() as u32,
        )
    };
    (copied != u32::MAX && copied != 0).then_some(raw)
}

fn mouse_events(mouse: &RAWMOUSE, mut emit: impl FnMut(CapturedEvent)) {
    // shortcut: absolute pointers (tablets, RDP, some VMs) send no motion in game mode;
    // convert them to deltas if Iris must be nested inside another remote session.
    let relative = mouse.usFlags.0 & MOUSE_MOVE_ABSOLUTE.0 == 0;
    let (dx, dy) = (mouse.lLastX, mouse.lLastY);
    if relative && (dx, dy) != (0, 0) {
        emit(CapturedEvent::RawMouseDelta { dx, dy });
    }

    // SAFETY: both union fields are plain integers.
    let buttons = unsafe { mouse.Anonymous.Anonymous };
    let flags = u32::from(buttons.usButtonFlags);
    // Down and up bits come in pairs, from button 1 to button 5.
    for button in 1..=5u8 {
        let down_bit = RI_MOUSE_BUTTON_1_DOWN << (2 * (button - 1));
        for (bit, down) in [(down_bit, true), (down_bit << 1, false)] {
            if flags & bit != 0 {
                emit(CapturedEvent::MouseButton { button, down });
            }
        }
    }

    let notches = f32::from(buttons.usButtonData as i16) / WHEEL_DELTA as f32;
    if flags & RI_MOUSE_WHEEL != 0 {
        emit(CapturedEvent::MouseWheel {
            dx: 0.0,
            dy: notches,
        });
    }
    if flags & RI_MOUSE_HWHEEL != 0 {
        emit(CapturedEvent::MouseWheel {
            dx: notches,
            dy: 0.0,
        });
    }
}

fn raw_key(keyboard: &RAWKEYBOARD) -> Option<(HidUsage, bool)> {
    // Filler around PrintScreen, Pause and the navigation keys.
    if keyboard.VKey == 0xFF {
        return None;
    }
    let flags = u32::from(keyboard.Flags);
    let usage = match (keyboard.MakeCode, flags & (RI_KEY_E0 | RI_KEY_E1)) {
        // Raw Input reports these two differently from the hook, which the shared table follows.
        (0x1D, RI_KEY_E1) => HidUsage::PAUSE,
        (0x45, 0) => HidUsage::NUM_LOCK,
        (code, prefix) => win_scancode_to_hid(code, prefix == RI_KEY_E0)?,
    };
    Some((usage, flags & RI_KEY_BREAK == 0))
}

/// Hides the cursor and confines it to a window's client area until dropped.
///
/// Windows counts `ShowCursor` calls per input queue, so a thread of its own joins the
/// window's queue. If that thread dies, Windows takes back its share of the count.
struct PointerLock {
    window: isize,
    stop: Option<Sender<()>>,
    thread: Option<JoinHandle<()>>,
}

impl PointerLock {
    fn new(window: isize) -> Result<Self, CaptureError> {
        let (stop, stopped) = channel();
        let (ready, locked) = sync_channel(1);
        let thread = Builder::new()
            .name("iris-pointer-lock".into())
            .spawn(move || hold_pointer(hwnd(window), &stopped, &ready))?;
        let lock = Self {
            window,
            stop: Some(stop),
            thread: Some(thread),
        };
        locked
            .recv()
            .map_err(|_| CaptureError::WorkerNotResponding)??;
        Ok(lock)
    }
}

impl Drop for PointerLock {
    fn drop(&mut self) {
        self.stop = None;
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn hold_pointer(window: HWND, stopped: &Receiver<()>, ready: &SyncSender<Result<(), Error>>) {
    let guards = AttachedInput::new(window).and_then(|attached| {
        let clip = ClippedCursor::new(window)?;
        Ok((clip, HiddenCursor::new(), attached))
    });
    // Tuple fields drop in order: unclip, show, detach.
    let (_clip, _hidden, _attached) = match guards {
        Ok(guards) => guards,
        Err(error) => {
            let _ = ready.send(Err(error));
            return;
        }
    };
    let _ = ready.send(Ok(()));
    while stopped.recv_timeout(CLIP_INTERVAL) == Err(RecvTimeoutError::Timeout) {
        // SAFETY: both calls accept any window handle.
        if unsafe { GetForegroundWindow() == GetAncestor(window, GA_ROOT) } {
            let _ = clip_to(window);
        }
    }
}

struct AttachedInput {
    own: u32,
    target: u32,
}

impl AttachedInput {
    fn new(window: HWND) -> Result<Self, Error> {
        // SAFETY: PeekMessageW gives this thread the message queue that attaching requires;
        // the other calls take plain IDs and fail cleanly on stale ones.
        unsafe {
            let _ = PeekMessageW(&mut MSG::default(), None, 0, 0, PM_NOREMOVE);
            let own = GetCurrentThreadId();
            let target = GetWindowThreadProcessId(window, None);
            if target == 0 {
                return Err(Error::from_win32());
            }
            AttachThreadInput(own, target, true).ok()?;
            Ok(Self { own, target })
        }
    }
}

impl Drop for AttachedInput {
    fn drop(&mut self) {
        // SAFETY: undoes the attach from `new`.
        let _ = unsafe { AttachThreadInput(self.own, self.target, false) };
    }
}

/// One `ShowCursor(false)`, balanced by exactly one `ShowCursor(true)`.
struct HiddenCursor(());

impl HiddenCursor {
    fn new() -> Self {
        // SAFETY: no preconditions.
        unsafe { ShowCursor(false) };
        Self(())
    }
}

impl Drop for HiddenCursor {
    fn drop(&mut self) {
        // SAFETY: no preconditions.
        unsafe { ShowCursor(true) };
    }
}

struct ClippedCursor(());

impl ClippedCursor {
    fn new(window: HWND) -> Result<Self, Error> {
        clip_to(window).map(|()| Self(()))
    }
}

impl Drop for ClippedCursor {
    fn drop(&mut self) {
        // SAFETY: a null rectangle frees the cursor.
        let _ = unsafe { ClipCursor(None) };
    }
}

fn clip_to(window: HWND) -> Result<(), Error> {
    let mut client = RECT::default();
    let mut origin = POINT::default();
    // SAFETY: the pointers are to live locals; a stale window makes the calls fail.
    unsafe {
        GetClientRect(window, &mut client)?;
        ClientToScreen(window, &mut origin).ok()?;
        ClipCursor(Some(&RECT {
            left: origin.x,
            top: origin.y,
            right: origin.x + client.right,
            bottom: origin.y + client.bottom,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use CapturedEvent::{MouseButton, MouseWheel, RawMouseDelta};

    fn parse_mouse(flags: MOUSE_STATE, buttons: u32, data: i16) -> Vec<CapturedEvent> {
        let mouse = RAWMOUSE {
            usFlags: flags,
            Anonymous: RAWMOUSE_0 {
                Anonymous: RAWMOUSE_0_0 {
                    usButtonFlags: buttons as u16,
                    usButtonData: data as u16,
                },
            },
            lLastX: -5,
            lLastY: 12,
            ..Default::default()
        };
        let mut events = Vec::new();
        mouse_events(&mouse, |event| events.push(event));
        events
    }

    #[test]
    fn mouse_packets_yield_every_event_they_carry() {
        let delta = RawMouseDelta { dx: -5, dy: 12 };
        let button = |button, down| MouseButton { button, down };
        for (flags, data, expected) in [
            (0, 0, vec![delta]),
            (
                RI_MOUSE_LEFT_BUTTON_DOWN | RI_MOUSE_RIGHT_BUTTON_UP,
                0,
                vec![delta, button(1, true), button(2, false)],
            ),
            (
                RI_MOUSE_MIDDLE_BUTTON_UP | RI_MOUSE_BUTTON_4_DOWN | RI_MOUSE_BUTTON_5_UP,
                0,
                vec![delta, button(3, false), button(4, true), button(5, false)],
            ),
            (
                RI_MOUSE_WHEEL,
                -120,
                vec![delta, MouseWheel { dx: 0.0, dy: -1.0 }],
            ),
            (
                RI_MOUSE_HWHEEL,
                60,
                vec![delta, MouseWheel { dx: 0.5, dy: 0.0 }],
            ),
        ] {
            assert_eq!(parse_mouse(MOUSE_MOVE_RELATIVE, flags, data), expected);
        }
    }

    #[test]
    fn absolute_positions_are_not_mistaken_for_deltas() {
        assert_eq!(parse_mouse(MOUSE_MOVE_ABSOLUTE, 0, 0), []);
    }

    #[test]
    fn keyboard_packets_map_to_physical_keys() {
        for (make, flags, vkey, expected) in [
            (0x1E, 0, 0x41, Some((HidUsage::A, true))),
            (0x1E, RI_KEY_BREAK, 0x41, Some((HidUsage::A, false))),
            (0x1D, RI_KEY_E0, 0x11, Some((HidUsage::RIGHT_CTRL, true))),
            (0x5B, RI_KEY_E0, 0x5B, Some((HidUsage::LEFT_META, true))),
            (0x45, 0, 0x90, Some((HidUsage::NUM_LOCK, true))),
            (0x1D, RI_KEY_E1, 0x13, Some((HidUsage::PAUSE, true))),
            // Second half of Pause, and the fake Shift around PrintScreen.
            (0x45, 0, 0xFF, None),
            (0x2A, RI_KEY_E0, 0xFF, None),
        ] {
            let packet = RAWKEYBOARD {
                MakeCode: make,
                Flags: flags as u16,
                VKey: vkey,
                ..Default::default()
            };
            assert_eq!(raw_key(&packet), expected, "{make:#x} {flags:#x}");
        }
    }

    /// Takes over the real keyboard and pointer for a moment and injects input:
    /// `cargo test -p iris-input-capture -- --ignored`.
    #[test]
    #[ignore = "needs an interactive desktop"]
    fn live_game_mode_round_trip() {
        use crate::{CaptureConfig, CaptureMode, InputCapture};
        use ::windows::Win32::UI::Input::KeyboardAndMouse::*;

        fn send(input: INPUT) {
            assert_eq!(unsafe { SendInput(&[input], size_of::<INPUT>() as i32) }, 1);
        }
        fn send_key(scancode: u16, down: bool) {
            let up = if down {
                KEYBD_EVENT_FLAGS(0)
            } else {
                KEYEVENTF_KEYUP
            };
            send(INPUT {
                r#type: INPUT_KEYBOARD,
                Anonymous: INPUT_0 {
                    ki: KEYBDINPUT {
                        wScan: scancode,
                        dwFlags: KEYEVENTF_SCANCODE | up,
                        ..Default::default()
                    },
                },
            });
        }
        fn pump(time: Duration) {
            let end = Instant::now() + time;
            let mut message = MSG::default();
            while Instant::now() < end {
                while unsafe { PeekMessageW(&mut message, None, 0, 0, PM_REMOVE) }.as_bool() {
                    unsafe { DispatchMessageW(&message) };
                }
                std::thread::sleep(Duration::from_millis(5));
            }
        }
        fn cursor_visible() -> bool {
            let mut info = CURSORINFO {
                cbSize: size_of::<CURSORINFO>() as u32,
                ..Default::default()
            };
            unsafe { GetCursorInfo(&mut info) }.unwrap();
            info.flags == CURSOR_SHOWING
        }
        fn clip() -> RECT {
            let mut rect = RECT::default();
            unsafe { GetClipCursor(&mut rect) }.unwrap();
            rect
        }

        let mut cursor = POINT::default();
        unsafe { GetCursorPos(&mut cursor) }.unwrap();
        let window = unsafe {
            CreateWindowExW(
                WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
                w!("STATIC"),
                None,
                WS_POPUP | WS_VISIBLE,
                cursor.x - 100,
                cursor.y - 100,
                200,
                200,
                None,
                None,
                None,
                None,
            )
        }
        .unwrap();
        pump(Duration::from_millis(100));
        let free = clip();

        let (tx, rx) = channel();
        let capture = InputCapture::new(CaptureConfig::default(), move |event| {
            let _ = tx.send(event);
        })
        .unwrap();
        capture
            .attach_window(WindowHandle::WindowsHwnd(window.0 as isize))
            .unwrap();
        capture.set_focused(true).unwrap();
        capture.set_mode(CaptureMode::GameMode).unwrap();
        send(INPUT {
            r#type: INPUT_MOUSE,
            Anonymous: INPUT_0 {
                mi: MOUSEINPUT {
                    dx: 3,
                    dy: -2,
                    dwFlags: MOUSEEVENTF_MOVE,
                    ..Default::default()
                },
            },
        });
        pump(Duration::from_millis(100));
        assert!(!cursor_visible());
        assert_eq!(clip().right - clip().left, 200);

        const F24: u16 = 0x76;
        send_key(F24, true);
        pump(Duration::from_millis(50));
        let leaked = unsafe { GetAsyncKeyState(i32::from(VK_F24.0)) } < 0;
        send_key(F24, false);
        pump(Duration::from_millis(50));
        assert!(!leaked, "the local OS saw a captured key");
        let events: Vec<_> = rx.try_iter().collect();
        assert!(
            events.contains(&RawMouseDelta { dx: 3, dy: -2 }),
            "{events:?}"
        );
        let keys: Vec<_> = events
            .into_iter()
            .filter(|event| matches!(event, CapturedEvent::RawKey { .. }))
            .collect();
        let f24 = |down| CapturedEvent::RawKey {
            hid_usage: HidUsage::F24,
            down,
        };
        assert_eq!(keys, [f24(true), f24(false)]);

        // Ctrl, Alt, Shift, G.
        const CHORD: [u16; 4] = [0x1D, 0x38, 0x2A, 0x22];
        for key in CHORD {
            send_key(key, true);
        }
        pump(Duration::from_millis(100));
        for key in CHORD {
            send_key(key, false);
        }
        pump(Duration::from_millis(100));
        assert_eq!(capture.mode(), CaptureMode::Disabled);
        assert!(cursor_visible());
        assert_eq!(clip(), free);
        let events: Vec<_> = rx.try_iter().collect();
        assert!(
            events.ends_with(&[
                CapturedEvent::EscapeChordTriggered,
                CapturedEvent::ReleaseAllKeys
            ]),
            "{events:?}"
        );

        capture.set_mode(CaptureMode::GameMode).unwrap();
        pump(Duration::from_millis(50));
        assert!(!cursor_visible());
        drop(capture);
        pump(Duration::from_millis(50));
        assert!(cursor_visible());
        assert_eq!(clip(), free);
        unsafe { DestroyWindow(window) }.unwrap();
    }
}
