//! macOS backend: a CoreGraphics event tap and cursor dissociation.

use std::cell::Cell;
use std::ffi::c_void;
use std::ptr::{null, null_mut};
use std::rc::Rc;
use std::sync::mpsc::{Receiver, SyncSender};
use std::time::Instant;

use iris_proto::hid::{macos_keycode_to_hid, HidUsage};

use crate::state::Verdict;
use crate::worker::{lock, service, Shared, SyncRequest};
use crate::{CaptureError, CapturedEvent, WindowHandle};

type CFTypeRef = *const c_void;
type CGEventRef = *mut c_void;
type TapCallback = extern "C" fn(*mut c_void, u32, CGEventRef, *mut c_void) -> CGEventRef;

#[repr(C)]
struct CFRunLoopSourceContext {
    version: isize,
    info: *mut c_void,
    retain: *const c_void,
    release: *const c_void,
    copy_description: *const c_void,
    equal: *const c_void,
    hash: *const c_void,
    schedule: *const c_void,
    cancel: *const c_void,
    perform: extern "C" fn(*mut c_void),
}

#[link(name = "CoreFoundation", kind = "framework")]
extern "C" {
    static kCFRunLoopDefaultMode: CFTypeRef;
    static kCFBooleanTrue: CFTypeRef;
    static kCFTypeDictionaryKeyCallBacks: c_void;
    static kCFTypeDictionaryValueCallBacks: c_void;

    fn CFRetain(object: CFTypeRef) -> CFTypeRef;
    fn CFRelease(object: CFTypeRef);
    fn CFDictionaryCreate(
        allocator: CFTypeRef,
        keys: *const CFTypeRef,
        values: *const CFTypeRef,
        count: isize,
        key_callbacks: *const c_void,
        value_callbacks: *const c_void,
    ) -> CFTypeRef;
    fn CFMachPortCreateRunLoopSource(
        allocator: CFTypeRef,
        port: CFTypeRef,
        order: isize,
    ) -> CFTypeRef;
    fn CFMachPortInvalidate(port: CFTypeRef);
    fn CFRunLoopGetCurrent() -> CFTypeRef;
    fn CFRunLoopAddSource(run_loop: CFTypeRef, source: CFTypeRef, mode: CFTypeRef);
    fn CFRunLoopRemoveSource(run_loop: CFTypeRef, source: CFTypeRef, mode: CFTypeRef);
    fn CFRunLoopRunInMode(mode: CFTypeRef, seconds: f64, return_after_source: u8) -> i32;
    fn CFRunLoopSourceCreate(
        allocator: CFTypeRef,
        order: isize,
        context: *mut CFRunLoopSourceContext,
    ) -> CFTypeRef;
    fn CFRunLoopSourceSignal(source: CFTypeRef);
    fn CFRunLoopWakeUp(run_loop: CFTypeRef);
}

#[link(name = "ApplicationServices", kind = "framework")]
extern "C" {
    static kAXTrustedCheckOptionPrompt: CFTypeRef;

    fn AXIsProcessTrusted() -> u8;
    fn AXIsProcessTrustedWithOptions(options: CFTypeRef) -> u8;
    fn CGEventTapCreate(
        tap: u32,
        place: u32,
        options: u32,
        events: u64,
        callback: TapCallback,
        user_info: *mut c_void,
    ) -> CFTypeRef;
    fn CGEventTapEnable(tap: CFTypeRef, enable: bool);
    fn CGEventGetFlags(event: CGEventRef) -> u64;
    fn CGEventGetIntegerValueField(event: CGEventRef, field: u32) -> i64;
    fn CGEventGetDoubleValueField(event: CGEventRef, field: u32) -> f64;
    fn CGAssociateMouseAndMouseCursorPosition(connected: u32) -> i32;
    fn CGMainDisplayID() -> u32;
    fn CGDisplayHideCursor(display: u32) -> i32;
    fn CGDisplayShowCursor(display: u32) -> i32;
}

const HID_EVENT_TAP: u32 = 0;
const SESSION_EVENT_TAP: u32 = 1;
const HEAD_INSERT_EVENT_TAP: u32 = 0;
const EVENT_TAP_OPTION_DEFAULT: u32 = 0;

// CGEventType
const LEFT_MOUSE_DOWN: u32 = 1;
const LEFT_MOUSE_UP: u32 = 2;
const RIGHT_MOUSE_DOWN: u32 = 3;
const RIGHT_MOUSE_UP: u32 = 4;
const MOUSE_MOVED: u32 = 5;
const LEFT_MOUSE_DRAGGED: u32 = 6;
const RIGHT_MOUSE_DRAGGED: u32 = 7;
const KEY_DOWN: u32 = 10;
const KEY_UP: u32 = 11;
const FLAGS_CHANGED: u32 = 12;
const SCROLL_WHEEL: u32 = 22;
const OTHER_MOUSE_DOWN: u32 = 25;
const OTHER_MOUSE_UP: u32 = 26;
const OTHER_MOUSE_DRAGGED: u32 = 27;
const TAP_DISABLED_BY_TIMEOUT: u32 = 0xFFFF_FFFE;
const TAP_DISABLED_BY_USER_INPUT: u32 = 0xFFFF_FFFF;

const KEYBOARD_EVENTS: [u32; 3] = [KEY_DOWN, KEY_UP, FLAGS_CHANGED];
const MOUSE_EVENTS: [u32; 11] = [
    LEFT_MOUSE_DOWN,
    LEFT_MOUSE_UP,
    RIGHT_MOUSE_DOWN,
    RIGHT_MOUSE_UP,
    MOUSE_MOVED,
    LEFT_MOUSE_DRAGGED,
    RIGHT_MOUSE_DRAGGED,
    SCROLL_WHEEL,
    OTHER_MOUSE_DOWN,
    OTHER_MOUSE_UP,
    OTHER_MOUSE_DRAGGED,
];

/// The CGEventMask of a tap. Mouse events are left out unless they are captured, because even a
/// tap that passes them on delays them and can upset other mouse and trackpad utilities.
fn event_mask(mouse: bool) -> u64 {
    let mouse_events: &[u32] = if mouse { &MOUSE_EVENTS } else { &[] };
    KEYBOARD_EVENTS
        .iter()
        .chain(mouse_events)
        .fold(0, |mask, event| mask | (1 << event))
}

// CGEventField
const MOUSE_BUTTON_NUMBER: u32 = 3;
const MOUSE_DELTA_X: u32 = 4;
const MOUSE_DELTA_Y: u32 = 5;
const KEYBOARD_AUTOREPEAT: u32 = 8;
const KEYBOARD_KEYCODE: u32 = 9;
const SCROLL_FIXED_DELTA_Y: u32 = 93;
const SCROLL_FIXED_DELTA_X: u32 = 94;

/// Whether macOS lets this process capture input.
pub fn accessibility_permission_granted() -> bool {
    // SAFETY: no preconditions.
    unsafe { AXIsProcessTrusted() != 0 }
}

/// Shows the system prompt that leads to the Accessibility settings, unless already granted.
pub fn request_accessibility_permission() {
    // SAFETY: one key and one value, both constant CF objects; the dictionary is released once.
    unsafe {
        let options = CFDictionaryCreate(
            null(),
            &raw const kAXTrustedCheckOptionPrompt,
            &raw const kCFBooleanTrue,
            1,
            &raw const kCFTypeDictionaryKeyCallBacks,
            &raw const kCFTypeDictionaryValueCallBacks,
        );
        AXIsProcessTrustedWithOptions(options);
        if !options.is_null() {
            CFRelease(options);
        }
    }
}

/// An owned CoreFoundation reference.
struct CfOwned(CFTypeRef);

impl CfOwned {
    /// `object` must be null or carry a reference that the caller owns.
    unsafe fn new(object: CFTypeRef) -> Option<Self> {
        // Not `then_some`: it builds its argument even for null, and dropping that aborts.
        if object.is_null() {
            return None;
        }
        Some(Self(object))
    }
}

impl Drop for CfOwned {
    fn drop(&mut self) {
        // SAFETY: owned and not null, see `new`.
        unsafe { CFRelease(self.0) };
    }
}

/// Wakes the worker's run loop through a source that stays signalled until it is handled.
pub(crate) struct Waker {
    run_loop: CfOwned,
    source: CfOwned,
}

// SAFETY: CFRunLoopSourceSignal, CFRunLoopWakeUp and CFRelease may be called from any thread.
unsafe impl Send for Waker {}
// SAFETY: as above.
unsafe impl Sync for Waker {}

impl Waker {
    /// Adds the source to the current thread's run loop.
    fn new() -> Option<Self> {
        extern "C" fn perform(_info: *mut c_void) {}
        let mut context = CFRunLoopSourceContext {
            version: 0,
            info: null_mut(),
            retain: null(),
            release: null(),
            copy_description: null(),
            equal: null(),
            hash: null(),
            schedule: null(),
            cancel: null(),
            perform,
        };
        // SAFETY: CoreFoundation copies `context`; null callbacks are allowed.
        unsafe {
            let source = CfOwned::new(CFRunLoopSourceCreate(null(), 0, &mut context))?;
            let run_loop = CfOwned::new(CFRetain(CFRunLoopGetCurrent()))?;
            CFRunLoopAddSource(run_loop.0, source.0, kCFRunLoopDefaultMode);
            Some(Self { run_loop, source })
        }
    }

    pub fn wake(&self) {
        // SAFETY: both references are alive.
        unsafe {
            CFRunLoopSourceSignal(self.source.0);
            CFRunLoopWakeUp(self.run_loop.0);
        }
    }
}

pub(crate) fn run(
    shared: Shared,
    requests: Receiver<SyncRequest>,
    ready: SyncSender<Result<Waker, CaptureError>>,
) {
    let mut session = Session {
        window: WindowHandle::None,
        shared,
        pointer_lock: None,
        tap: None,
    };
    let waker = Waker::new().ok_or(CaptureError::WorkerNotResponding);
    let failed = waker.is_err();
    let _ = ready.send(waker);
    if failed {
        return;
    }
    while service(&requests, &mut session).is_continue() {
        // Returns after each event, so an escape is applied right away.
        // SAFETY: runs this thread's own run loop.
        unsafe { CFRunLoopRunInMode(kCFRunLoopDefaultMode, 1e9, 1) };
    }
}

/// Everything the worker holds from the OS. Fields drop in order: pointer first.
pub(crate) struct Session {
    /// Unused here: dissociating the cursor locks it without a window.
    pub window: WindowHandle,
    shared: Shared,
    pointer_lock: Option<PointerLock>,
    tap: Option<EventTap>,
}

impl Session {
    pub fn apply(&mut self) -> Result<(), CaptureError> {
        let (locked, needs_keyboard) = {
            let state = lock(&self.shared);
            (state.pointer_locked(), state.needs_keyboard(Instant::now()))
        };
        if !locked {
            self.pointer_lock = None;
        }
        if !needs_keyboard {
            self.tap = None;
        }
        // The tap comes before the pointer lock, so the escape chord always works.
        if needs_keyboard && self.tap.as_ref().is_none_or(|tap| tap.mouse != locked) {
            // The old tap goes only once the new one works, so no key slips through in between.
            self.tap = Some(EventTap::new(self.shared.clone(), locked)?);
        }
        if locked && self.pointer_lock.is_none() {
            self.pointer_lock = Some(PointerLock::new()?);
        }
        Ok(())
    }
}

/// Freezes and hides the cursor until dropped.
struct PointerLock(());

impl PointerLock {
    fn new() -> Result<Self, CaptureError> {
        // SAFETY: no preconditions.
        let error = unsafe { CGAssociateMouseAndMouseCursorPosition(0) };
        if error != 0 {
            return Err(CaptureError::CoreGraphics(error));
        }
        // SAFETY: as above. Hide calls are counted; `drop` makes the one matching show call.
        unsafe { CGDisplayHideCursor(CGMainDisplayID()) };
        Ok(Self(()))
    }
}

impl Drop for PointerLock {
    fn drop(&mut self) {
        // SAFETY: no preconditions.
        unsafe {
            CGAssociateMouseAndMouseCursorPosition(1);
            CGDisplayShowCursor(CGMainDisplayID());
        }
    }
}

struct TapContext {
    shared: Shared,
    /// For re-enabling the tap from its own callback. Null until created.
    port: Cell<CFTypeRef>,
}

struct EventTap {
    /// Whether it taps the mouse besides the keyboard.
    mouse: bool,
    port: CfOwned,
    source: CfOwned,
    /// The callback's user data, so it must outlive the port.
    _context: Rc<TapContext>,
}

impl EventTap {
    /// Adds the tap to the current thread's run loop.
    fn new(shared: Shared, mouse: bool) -> Result<Self, CaptureError> {
        let context = Rc::new(TapContext {
            shared,
            port: Cell::new(null()),
        });
        // SAFETY: `context` outlives the port, and the callback only runs on this thread.
        unsafe {
            let port = [HID_EVENT_TAP, SESSION_EVENT_TAP]
                .into_iter()
                .find_map(|location| {
                    CfOwned::new(CGEventTapCreate(
                        location,
                        HEAD_INSERT_EVENT_TAP,
                        EVENT_TAP_OPTION_DEFAULT,
                        event_mask(mouse),
                        tap_callback,
                        Rc::as_ptr(&context).cast_mut().cast(),
                    ))
                })
                .ok_or(CaptureError::EventTapDenied)?;
            context.port.set(port.0);
            let source = CfOwned::new(CFMachPortCreateRunLoopSource(null(), port.0, 0))
                .ok_or(CaptureError::EventTapDenied)?;
            CFRunLoopAddSource(CFRunLoopGetCurrent(), source.0, kCFRunLoopDefaultMode);
            CGEventTapEnable(port.0, true);
            Ok(Self {
                mouse,
                port,
                source,
                _context: context,
            })
        }
    }
}

impl Drop for EventTap {
    fn drop(&mut self) {
        // SAFETY: runs on the thread whose run loop holds the source; both are still alive.
        unsafe {
            CGEventTapEnable(self.port.0, false);
            CFRunLoopRemoveSource(CFRunLoopGetCurrent(), self.source.0, kCFRunLoopDefaultMode);
            CFMachPortInvalidate(self.port.0);
        }
    }
}

extern "C" fn tap_callback(
    _proxy: *mut c_void,
    event_type: u32,
    event: CGEventRef,
    user_info: *mut c_void,
) -> CGEventRef {
    // SAFETY: `user_info` is the TapContext that EventTap keeps alive.
    let context = unsafe { &*user_info.cast::<TapContext>() };
    if matches!(
        event_type,
        TAP_DISABLED_BY_TIMEOUT | TAP_DISABLED_BY_USER_INPUT
    ) {
        // SAFETY: the port is alive while its callback runs.
        unsafe { CGEventTapEnable(context.port.get(), true) };
        return event;
    }
    match context.handle(event_type, event) {
        Verdict::Suppress => null_mut(),
        Verdict::Pass => event,
    }
}

impl TapContext {
    fn handle(&self, event_type: u32, event: CGEventRef) -> Verdict {
        // SAFETY: `event` is valid for the duration of the callback.
        let int = |field| unsafe { CGEventGetIntegerValueField(event, field) };
        // SAFETY: as above.
        let double = |field| unsafe { CGEventGetDoubleValueField(event, field) };
        let mut state = lock(&self.shared);
        match event_type {
            KEY_DOWN | KEY_UP | FLAGS_CHANGED => {
                let now = Instant::now();
                let usage = u16::try_from(int(KEYBOARD_KEYCODE))
                    .ok()
                    .and_then(macos_keycode_to_hid);
                if event_type != FLAGS_CHANGED {
                    // A repeat of a key we never saw go down was pressed before capture.
                    let repeat = int(KEYBOARD_AUTOREPEAT) != 0;
                    return state.key(usage, event_type == KEY_DOWN, repeat, now);
                }
                if usage == Some(HidUsage::CAPS_LOCK) {
                    // macOS reports one change per press, not a down and an up.
                    let verdict = state.key(usage, true, false, now);
                    state.key(usage, false, false, now);
                    return verdict;
                }
                // SAFETY: as above.
                let flags = unsafe { CGEventGetFlags(event) };
                state.key(usage, flags & modifier_flag(usage) != 0, false, now)
            }
            MOUSE_MOVED | LEFT_MOUSE_DRAGGED | RIGHT_MOUSE_DRAGGED | OTHER_MOUSE_DRAGGED => state
                .mouse(CapturedEvent::RawMouseDelta {
                    dx: int(MOUSE_DELTA_X) as i32,
                    dy: int(MOUSE_DELTA_Y) as i32,
                }),
            LEFT_MOUSE_DOWN | RIGHT_MOUSE_DOWN | OTHER_MOUSE_DOWN | LEFT_MOUSE_UP
            | RIGHT_MOUSE_UP | OTHER_MOUSE_UP => {
                // macOS counts from 0 in the same order: left, right, middle, back, forward.
                match u8::try_from(int(MOUSE_BUTTON_NUMBER) + 1) {
                    Ok(button) => state.mouse(CapturedEvent::MouseButton {
                        button,
                        down: matches!(
                            event_type,
                            LEFT_MOUSE_DOWN | RIGHT_MOUSE_DOWN | OTHER_MOUSE_DOWN
                        ),
                    }),
                    Err(_) => Verdict::Pass,
                }
            }
            SCROLL_WHEEL => state.mouse(CapturedEvent::MouseWheel {
                // macOS counts leftward scrolling as positive.
                dx: -double(SCROLL_FIXED_DELTA_X) as f32,
                dy: double(SCROLL_FIXED_DELTA_Y) as f32,
            }),
            _ => Verdict::Pass,
        }
    }
}

/// The flag bit that is set while this modifier is down. The per-side bits are the
/// `NX_DEVICE*KEYMASK` values from IOKit's `IOLLEvent.h`.
fn modifier_flag(usage: Option<HidUsage>) -> u64 {
    match usage {
        Some(HidUsage::LEFT_CTRL) => 0x0001,
        Some(HidUsage::LEFT_SHIFT) => 0x0002,
        Some(HidUsage::RIGHT_SHIFT) => 0x0004,
        Some(HidUsage::LEFT_META) => 0x0008,
        Some(HidUsage::RIGHT_META) => 0x0010,
        Some(HidUsage::LEFT_ALT) => 0x0020,
        Some(HidUsage::RIGHT_ALT) => 0x0040,
        Some(HidUsage::RIGHT_CTRL) => 0x2000,
        // Fn (kCGEventFlagMaskSecondaryFn), which has no HID keyboard usage.
        _ => 0x0080_0000,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What a refused event tap returns. Releasing it would abort the process.
    #[test]
    fn null_is_not_owned_or_released() {
        // SAFETY: null is allowed.
        assert!(unsafe { CfOwned::new(null()) }.is_none());
    }

    #[test]
    fn the_mouse_is_tapped_only_when_captured() {
        // As CoreGraphics numbers them: key down, key up and flags changed.
        assert_eq!(event_mask(false), 0x1C00);
        // Also mouse 1 to 7, scroll wheel 22, and other mouse buttons 25 to 27.
        assert_eq!(event_mask(true), 0x0E40_1CFE);
    }
}
