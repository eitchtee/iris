//! Keeps the mouse and keyboard at this computer from doing anything, but not remote input. A
//! shortcut on that keyboard ends it.

pub(crate) use os::Block;

/// Called on the thread that receives input, so it must not wait for anything.
pub type OnExit = Box<dyn Fn() + Send + Sync>;

/// What to press, for the people here.
pub(crate) const EXIT_SHORTCUT: &str = if cfg!(target_os = "macos") {
    "Control+Option+Shift+Esc"
} else {
    "Ctrl+Alt+Shift+Esc"
};

/// Spots [`EXIT_SHORTCUT`] in what is pressed here.
#[cfg(any(windows, target_os = "macos"))]
#[derive(Default)]
struct Exit {
    down: Vec<u32>,
    armed: bool,
}

#[cfg(any(windows, target_os = "macos"))]
impl Exit {
    /// Whether this key completes the shortcut. That is when Esc comes up, as it would repeat into
    /// the active window if input worked again while it is down.
    fn key(&mut self, key: u32, down: bool) -> bool {
        if key == os::ESCAPE {
            if down {
                let held = |sides: &[u32; 2]| sides.iter().any(|key| self.down.contains(key));
                self.armed |= os::MODIFIERS.iter().all(held);
                return false;
            }
            return std::mem::take(&mut self.armed);
        }
        self.down.retain(|held| *held != key);
        if down {
            self.down.push(key);
        }
        false
    }
}

/// Whether to drop input from the devices here. `up` is the key or button that it releases.
/// Whatever was `held` before may still come up once, or it would stay down for programs.
#[cfg(any(windows, target_os = "macos"))]
fn blocks(held: &mut Vec<u32>, up: Option<u32>) -> bool {
    match up.and_then(|up| held.iter().position(|h| *h == up)) {
        Some(index) => {
            held.swap_remove(index);
            false
        }
        None => true,
    }
}

#[cfg(windows)]
mod os {
    use std::cell::RefCell;
    use std::sync::mpsc::{channel, Sender};
    use std::thread::{self, JoinHandle};

    use windows::core::{Error, Owned};
    use windows::Win32::Foundation::{LPARAM, LRESULT, WPARAM};
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::System::Threading::GetCurrentThreadId;
    use windows::Win32::UI::Input::KeyboardAndMouse::{
        GetAsyncKeyState, VK_ESCAPE, VK_LBUTTON, VK_LCONTROL, VK_LMENU, VK_LSHIFT, VK_MBUTTON,
        VK_RBUTTON, VK_RCONTROL, VK_RMENU, VK_RSHIFT, VK_XBUTTON1, VK_XBUTTON2,
    };
    use windows::Win32::UI::WindowsAndMessaging::*;

    use super::{blocks, Exit, OnExit};

    pub const ESCAPE: u32 = VK_ESCAPE.0 as u32;
    /// Left and right.
    pub const MODIFIERS: [[u32; 2]; 3] = [
        [VK_LCONTROL.0 as u32, VK_RCONTROL.0 as u32],
        [VK_LMENU.0 as u32, VK_RMENU.0 as u32],
        [VK_LSHIFT.0 as u32, VK_RSHIFT.0 as u32],
    ];

    /// How often the hooks are renewed. Windows silently drops one that once answered too slowly.
    const RENEW_MS: u32 = 2000;

    thread_local! {
        /// Hook procedures take no user data, but run on the thread that installed them.
        static HELD: RefCell<Vec<u32>> = const { RefCell::new(Vec::new()) };
        static EXIT: RefCell<Option<(Exit, OnExit)>> = const { RefCell::new(None) };
    }

    /// Input is blocked until this is dropped or someone here presses the shortcut.
    pub struct Block {
        thread_id: u32,
        thread: Option<JoinHandle<()>>,
    }

    impl Block {
        pub fn new(on_exit: OnExit) -> Result<Self, String> {
            let (ready, started) = channel();
            let thread = thread::Builder::new()
                .name("local-input-block".into())
                .spawn(move || run(on_exit, &ready))
                .map_err(|e| e.to_string())?;
            let thread_id = started
                .recv()
                .unwrap_or_else(|_| Err("its thread panicked".into()))?;
            Ok(Self {
                thread_id,
                thread: Some(thread),
            })
        }
    }

    impl Drop for Block {
        fn drop(&mut self) {
            // It may have ended already, because of the shortcut.
            // SAFETY: no preconditions. The ID isn't reused, as nobody has joined the thread.
            let _ = unsafe { PostThreadMessageW(self.thread_id, WM_QUIT, WPARAM(0), LPARAM(0)) };
            if let Some(thread) = self.thread.take() {
                let _ = thread.join();
            }
        }
    }

    fn run(on_exit: OnExit, ready: &Sender<Result<u32, String>>) {
        EXIT.set(Some((Exit::default(), on_exit)));
        // SAFETY: no preconditions.
        let down = |key: &u32| unsafe { GetAsyncKeyState(*key as i32) } < 0;
        HELD.set((1..=0xFE).filter(down).map(swappable).collect());
        let mut hooks = match install() {
            Ok(hooks) => hooks,
            Err(e) => {
                let _ = ready.send(Err(e.to_string()));
                return;
            }
        };
        let mut message = MSG::default();
        // SAFETY: plain message loop on this thread's own queue, which peeking makes.
        unsafe {
            let _ = PeekMessageW(&mut message, None, 0, 0, PM_NOREMOVE);
            if SetTimer(None, 0, RENEW_MS, None) == 0 {
                log::warn!("the mouse and keyboard here may start to work again");
            }
            let _ = ready.send(Ok(GetCurrentThreadId()));
            // 0 for `WM_QUIT`, and -1 for an error.
            while GetMessageW(&mut message, None, 0, 0).0 > 0 {
                if message.message == WM_TIMER {
                    // The old ones go only once the new ones are there, so nothing slips through.
                    if let Ok(new) = install() {
                        hooks = new;
                    }
                }
            }
        }
        drop(hooks);
    }

    fn install() -> Result<[Owned<HHOOK>; 2], Error> {
        // SAFETY: both have the right signature and live as long as the process. `Owned` unhooks
        // on drop.
        unsafe {
            let module = GetModuleHandleW(None)?.into();
            let hook = |id, procedure| {
                SetWindowsHookExW(id, Some(procedure), Some(module), 0).map(|hook| Owned::new(hook))
            };
            Ok([
                hook(WH_KEYBOARD_LL, keyboard)?,
                hook(WH_MOUSE_LL, mouse as _)?,
            ])
        }
    }

    /// Windows can swap these two, and does so for messages but not for the state of the buttons.
    fn swappable(key: u32) -> u32 {
        if key == u32::from(VK_RBUTTON.0) {
            VK_LBUTTON.0.into()
        } else {
            key
        }
    }

    unsafe extern "system" fn keyboard(code: i32, w: WPARAM, l: LPARAM) -> LRESULT {
        if code == HC_ACTION as i32 {
            // SAFETY: for `HC_ACTION`, `l` points to one that is valid for this call.
            let info = unsafe { &*(l.0 as *const KBDLLHOOKSTRUCT) };
            let up = info.flags.contains(LLKHF_UP);
            if !info.flags.contains(LLKHF_INJECTED) {
                EXIT.with_borrow_mut(|exit| {
                    if let Some((exit, on_exit)) = exit {
                        if exit.key(info.vkCode, !up) {
                            on_exit();
                            // Input works again even if nobody drops the block.
                            // SAFETY: no preconditions.
                            unsafe { PostQuitMessage(0) };
                        }
                    }
                });
                if HELD.with_borrow_mut(|h| blocks(h, up.then_some(info.vkCode))) {
                    return LRESULT(1);
                }
            }
        }
        // SAFETY: forwards the arguments unchanged.
        unsafe { CallNextHookEx(None, code, w, l) }
    }

    unsafe extern "system" fn mouse(code: i32, w: WPARAM, l: LPARAM) -> LRESULT {
        if code == HC_ACTION as i32 {
            // SAFETY: as in `keyboard`.
            let info = unsafe { &*(l.0 as *const MSLLHOOKSTRUCT) };
            let up = match w.0 as u32 {
                WM_LBUTTONUP | WM_RBUTTONUP => Some(VK_LBUTTON),
                WM_MBUTTONUP => Some(VK_MBUTTON),
                WM_XBUTTONUP if info.mouseData >> 16 == u32::from(XBUTTON1) => Some(VK_XBUTTON1),
                WM_XBUTTONUP => Some(VK_XBUTTON2),
                _ => None,
            };
            let up = up.map(|key| key.0.into());
            if info.flags & LLMHF_INJECTED == 0 && HELD.with_borrow_mut(|h| blocks(h, up)) {
                return LRESULT(1);
            }
        }
        // SAFETY: forwards the arguments unchanged.
        unsafe { CallNextHookEx(None, code, w, l) }
    }
}

#[cfg(target_os = "macos")]
// Apple's names, in patterns.
#[allow(non_upper_case_globals)]
mod os {
    use std::cell::{Cell, RefCell};
    use std::ffi::c_void;
    use std::ptr::null;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::mpsc::{channel, Sender};
    use std::sync::Arc;
    use std::thread;

    use super::{blocks, Exit, OnExit};
    use crate::mac::ffi::*;

    pub const ESCAPE: u32 = 0x35;
    /// Left and right.
    pub const MODIFIERS: [[u32; 2]; 3] = [[0x3B, 0x3E], [0x3A, 0x3D], [0x38, 0x3C]];

    /// How often the tap's thread looks whether it should end, in seconds.
    const CHECK_INTERVAL: f64 = 0.1;
    /// Added to the numbers of mouse buttons, to tell them from keycodes.
    const BUTTON: u32 = 1 << 16;

    const EVENTS: [u32; 15] = [
        kCGEventLeftMouseDown,
        kCGEventLeftMouseUp,
        kCGEventRightMouseDown,
        kCGEventRightMouseUp,
        kCGEventMouseMoved,
        kCGEventLeftMouseDragged,
        kCGEventRightMouseDragged,
        kCGEventKeyDown,
        kCGEventKeyUp,
        kCGEventFlagsChanged,
        NX_SYSDEFINED,
        kCGEventScrollWheel,
        kCGEventOtherMouseDown,
        kCGEventOtherMouseUp,
        kCGEventOtherMouseDragged,
    ];

    /// Input is blocked until shortly after this is dropped or someone here presses the shortcut.
    pub struct Block(Arc<AtomicBool>);

    impl Block {
        pub fn new(on_exit: OnExit) -> Result<Self, String> {
            let block = Self(Arc::default());
            let stop = block.0.clone();
            let (ready, started) = channel();
            thread::Builder::new()
                .name("local-input-block".into())
                .spawn(move || run(&stop, on_exit, &ready))
                .map_err(|e| e.to_string())?;
            started
                .recv()
                .unwrap_or_else(|_| Err("its thread panicked".into()))?;
            Ok(block)
        }
    }

    impl Drop for Block {
        fn drop(&mut self) {
            self.0.store(true, Ordering::Relaxed);
        }
    }

    struct Context<'a> {
        stop: &'a AtomicBool,
        exit: RefCell<Exit>,
        on_exit: OnExit,
        held: RefCell<Vec<u32>>,
        /// For enabling the tap again from its own callback. Null until created.
        port: Cell<CFTypeRef>,
    }

    fn run(stop: &AtomicBool, on_exit: OnExit, ready: &Sender<Result<(), String>>) {
        let state = kCGEventSourceStateHIDSystemState;
        // SAFETY: no preconditions.
        let keys = (0..128).filter(|key| unsafe { CGEventSourceKeyState(state, *key as u16) });
        // SAFETY: as above.
        let buttons = (0..32).filter(|button| unsafe { CGEventSourceButtonState(state, *button) });
        let context = Context {
            stop,
            exit: RefCell::default(),
            on_exit,
            held: RefCell::new(keys.chain(buttons.map(|button| BUTTON | button)).collect()),
            port: Cell::new(null()),
        };
        // SAFETY: `context` outlives the port, whose callback only runs on this thread. Both
        // references are released once.
        unsafe {
            let port = CGEventTapCreate(
                kCGHIDEventTap,
                kCGHeadInsertEventTap,
                kCGEventTapOptionDefault,
                EVENTS.iter().fold(0, |mask, event| mask | (1 << event)),
                callback,
                (&raw const context).cast_mut().cast(),
            );
            if port.is_null() {
                let _ = ready.send(Err("macOS does not allow it without Accessibility".into()));
                return;
            }
            context.port.set(port);
            let source = CFMachPortCreateRunLoopSource(null(), port, 0);
            if source.is_null() {
                let _ = ready.send(Err("its events cannot be received".into()));
            } else {
                CFRunLoopAddSource(CFRunLoopGetCurrent(), source, kCFRunLoopDefaultMode);
                let _ = ready.send(Ok(()));
                while !stop.load(Ordering::Relaxed)
                    && CFRunLoopRunInMode(kCFRunLoopDefaultMode, CHECK_INTERVAL, 0)
                        != kCFRunLoopRunFinished
                {}
                CFRelease(source);
            }
            CFMachPortInvalidate(port);
            CFRelease(port);
        }
    }

    extern "C" fn callback(
        _proxy: *mut c_void,
        kind: u32,
        event: CGEventRef,
        context: *mut c_void,
    ) -> CGEventRef {
        // SAFETY: the one in `run`, which outlives the tap.
        let context = unsafe { &*context.cast::<Context>() };
        if matches!(
            kind,
            kCGEventTapDisabledByTimeout | kCGEventTapDisabledByUserInput
        ) {
            // SAFETY: the port is alive while its callback runs.
            unsafe { CGEventTapEnable(context.port.get(), true) };
            return event;
        }
        // SAFETY: `event` is valid during the callback.
        let field = |field| unsafe { CGEventGetIntegerValueField(event, field) };
        // Other programs' events, such as those of accessibility tools, have a process.
        let from_device =
            field(kCGEventSourceUserData) != IRIS_EVENT && field(kCGEventSourceUnixProcessID) == 0;
        if !from_device {
            return event;
        }
        let key = field(kCGKeyboardEventKeycode) as u32;
        let down = match kind {
            kCGEventKeyDown => Some(true),
            kCGEventKeyUp => Some(false),
            // SAFETY: as above.
            kCGEventFlagsChanged => Some(unsafe { CGEventGetFlags(event) } & side(key) != 0),
            _ => None,
        };
        if down.is_some_and(|down| context.exit.borrow_mut().key(key, down)) {
            (context.on_exit)();
            // Input works again even if nobody drops the block.
            context.stop.store(true, Ordering::Relaxed);
        }
        let up = match kind {
            // For modifiers going down too, but those that are held can only come up.
            kCGEventKeyUp | kCGEventFlagsChanged => Some(key),
            kCGEventLeftMouseUp | kCGEventRightMouseUp | kCGEventOtherMouseUp => {
                Some(BUTTON | field(kCGMouseEventButtonNumber) as u32)
            }
            _ => None,
        };
        if blocks(&mut context.held.borrow_mut(), up) {
            return std::ptr::null_mut();
        }
        event
    }

    /// The flag that is set while this modifier is down, for those in [`MODIFIERS`].
    fn side(keycode: u32) -> u64 {
        match keycode {
            0x38 => NX_DEVICELSHIFTKEYMASK,
            0x3C => NX_DEVICERSHIFTKEYMASK,
            0x3B => NX_DEVICELCTLKEYMASK,
            0x3E => NX_DEVICERCTLKEYMASK,
            0x3A => NX_DEVICELALTKEYMASK,
            0x3D => NX_DEVICERALTKEYMASK,
            _ => 0,
        }
    }
}

#[cfg(not(any(windows, target_os = "macos")))]
mod os {
    pub struct Block;

    impl Block {
        pub fn new(_: super::OnExit) -> Result<Self, String> {
            Err("not supported on this OS".into())
        }
    }
}

#[cfg(all(test, any(windows, target_os = "macos")))]
mod tests {
    use super::*;

    #[test]
    fn only_what_was_held_comes_up_and_only_once() {
        let mut held = vec![1, 2];
        assert!(blocks(&mut held, None));
        assert!(blocks(&mut held, Some(3)));
        assert!(!blocks(&mut held, Some(1)));
        assert!(blocks(&mut held, Some(1)));
        assert!(!blocks(&mut held, Some(2)));
    }

    #[test]
    fn the_shortcut_ends_it_once_esc_comes_up() {
        let [[ctrl, _], [alt, right_alt], [shift, _]] = os::MODIFIERS;
        let mut exit = Exit::default();
        let mut press = |keys: &[(u32, bool)]| -> Vec<bool> {
            keys.iter()
                .map(|&(key, down)| exit.key(key, down))
                .collect()
        };
        let esc = os::ESCAPE;
        // Not without all three, nor with one that is up again.
        let keys = [(ctrl, true), (shift, true), (esc, true), (esc, false)];
        assert_eq!(press(&keys), [false; 4]);
        let keys = [(alt, true), (alt, false), (esc, true), (esc, false)];
        assert_eq!(press(&keys), [false; 4]);
        // Either side counts, and the others may come up before Esc, which repeats.
        let keys = [(right_alt, true), (esc, true), (ctrl, false), (esc, true)];
        assert_eq!(press(&keys), [false; 4]);
        assert_eq!(press(&[(esc, false), (esc, false)]), [true, false]);
    }

    /// Blocks the real mouse and keyboard for a moment, and presses F24, which nothing uses.
    #[cfg(windows)]
    #[test]
    #[ignore = "needs a desktop that is not locked"]
    fn remote_input_still_works() {
        use crate::live_input::{InputInjector, KeyAction, NativeInputInjector};
        use iris_proto::hid::HidUsage;
        use windows::Win32::Foundation::POINT;
        use windows::Win32::UI::Input::KeyboardAndMouse::{GetAsyncKeyState, VK_F24};
        use windows::Win32::UI::WindowsAndMessaging::GetCursorPos;

        let cursor = || {
            let mut at = POINT::default();
            unsafe { GetCursorPos(&mut at) }.unwrap();
            at
        };
        let mut input = NativeInputInjector::new().unwrap();
        let _block = Block::new(Box::new(|| {})).unwrap();
        let before = cursor();
        input.move_by(5, 5);
        let moved = cursor() != before;
        input.move_by(-5, -5);
        input.raw_key(HidUsage::F24, KeyAction::Down);
        let pressed = unsafe { GetAsyncKeyState(VK_F24.0.into()) } < 0;
        input.raw_key(HidUsage::F24, KeyAction::Up);
        let released = unsafe { GetAsyncKeyState(VK_F24.0.into()) } >= 0;
        assert_eq!((moved, pressed, released), (true, true, true));
    }
}
