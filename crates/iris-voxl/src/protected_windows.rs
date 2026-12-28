//! Windows that only the person at this machine may use: they decide who gets in and what remote
//! users may do, so remote input must not reach them. They belong to this program, or to the app
//! that controls it.

use std::sync::LazyLock;

use iris_proto::protocol::{DisplayInfo, InputEvent, MouseButton};
use parking_lot::Mutex;
use tokio::sync::watch;

use crate::live_input::global_point;

static WINDOWS: LazyLock<watch::Sender<Vec<usize>>> = LazyLock::new(watch::Sender::default);

/// What the system knows a window by, in every process and on any thread. Takes an `HWND` on
/// Windows, and a pointer to a live `NSWindow` on macOS, there on the main thread.
pub fn window_id(handle: usize) -> usize {
    platform::id(handle)
}

/// Takes a [`window_id`]. [`unregister_protected_window`] must follow before the window is gone for
/// good, because the system may give its ID to another one.
pub fn register_protected_window(id: usize) {
    WINDOWS.send_modify(|windows| windows.push(id));
}

/// Undoes one registration.
pub fn unregister_protected_window(id: usize) {
    WINDOWS.send_modify(|windows| {
        if let Some(index) = windows.iter().position(|known| *known == id) {
            windows.swap_remove(index);
        }
    });
}

/// The IDs of all protected windows, now and later.
pub fn protected_windows() -> watch::Receiver<Vec<usize>> {
    WINDOWS.subscribe()
}

/// Whether a click here would reach a protected window. Takes the units of [`DisplayInfo`].
pub fn point_is_protected(x: i32, y: i32) -> bool {
    let ids = ids();
    !ids.is_empty() && platform::covers(&ids, x, y)
}

/// Lets remote users drag this protected window by its title bar. Marks the window itself, so that
/// it counts in every process. Takes an `HWND`.
#[cfg(windows)]
pub fn allow_moving(handle: usize) {
    platform::allow_moving(handle);
}

/// Whether typed keys would reach a protected window.
pub fn foreground_is_protected() -> bool {
    let ids = ids();
    !ids.is_empty() && platform::has_foreground(&ids)
}

fn ids() -> Vec<usize> {
    WINDOWS.borrow().clone()
}

/// Whether to drop this input of a remote user. Has to see all of it, in order. `display` is the
/// one that absolute positions refer to.
pub fn blocks(event: &InputEvent, display: Option<&DisplayInfo>) -> bool {
    /// Where the last move went, which the system may not have carried out yet.
    static AIMED: Mutex<Option<(i32, i32)>> = Mutex::new(None);

    match event {
        InputEvent::MouseMoveAbs { x, y, .. } => {
            if let Some(display) = display {
                let (x, y) = global_point(display, *x, *y);
                *AIMED.lock() = Some((x.floor() as i32, y.floor() as i32));
            }
            false
        }
        InputEvent::MouseMoveRel { .. } => {
            *AIMED.lock() = None;
            false
        }
        InputEvent::MouseButton { down: true, .. } | InputEvent::MouseScroll { .. } => {
            // Other buttons open the window's menu.
            let button = MouseButton::Left;
            let may_drag = *event == InputEvent::MouseButton { button, down: true };
            let aimed = *AIMED.lock();
            let mut places = aimed.into_iter().chain(platform::cursor());
            places
                .any(|(x, y)| point_is_protected(x, y) && !(may_drag && platform::is_handle(x, y)))
        }
        InputEvent::KeySym { down: true, .. }
        | InputEvent::RawKey { down: true, .. }
        | InputEvent::TextInput { .. } => foreground_is_protected(),
        // Whatever is held must still come up.
        InputEvent::MouseButton { down: false, .. }
        | InputEvent::KeySym { down: false, .. }
        | InputEvent::RawKey { down: false, .. }
        | InputEvent::ReleaseAllKeys => false,
    }
}

#[cfg(windows)]
mod platform {
    use windows::core::{w, PCWSTR};
    use windows::Win32::Foundation::{HANDLE, HWND, LPARAM, POINT, WPARAM};
    use windows::Win32::UI::WindowsAndMessaging::{
        GetAncestor, GetCursorPos, GetForegroundWindow, GetPropW, SendMessageTimeoutW, SetPropW,
        WindowFromPoint, GA_ROOT, HTCAPTION, SMTO_ABORTIFHUNG, WM_NCHITTEST,
    };

    use crate::displays::PhysicalPixels;

    const MOVABLE: PCWSTR = w!("IrisRemotelyMovable");
    /// In milliseconds. Input waits meanwhile.
    const ANSWER_TIMEOUT: u32 = 100;

    pub fn id(handle: usize) -> usize {
        handle
    }

    pub fn allow_moving(handle: usize) {
        // SAFETY: only stores a number with the window, which never is used as a handle.
        let set = unsafe { SetPropW(HWND(handle as _), MOVABLE, Some(HANDLE(1 as _))) };
        if let Err(e) = set {
            log::warn!("remote users cannot move a protected window: {e}");
        }
    }

    /// Whether dragging from here moves a window that allows it.
    pub fn is_handle(x: i32, y: i32) -> bool {
        let _dpi = PhysicalPixels::enter();
        let at = LPARAM(((y as u16 as u32) << 16 | x as u16 as u32) as isize);
        let mut part = 0;
        // SAFETY: no preconditions, and `part` outlives the call.
        unsafe {
            let window = GetAncestor(WindowFromPoint(POINT { x, y }), GA_ROOT);
            if GetPropW(window, MOVABLE).is_invalid() {
                return false;
            }
            let answered = SendMessageTimeoutW(
                window,
                WM_NCHITTEST,
                WPARAM(0),
                at,
                SMTO_ABORTIFHUNG,
                ANSWER_TIMEOUT,
                Some(&mut part),
            );
            answered.0 != 0 && part == HTCAPTION as usize
        }
    }

    fn is_one_of(ids: &[usize], window: HWND) -> bool {
        // SAFETY: no preconditions; a window that is gone has no ancestor.
        let root = unsafe { GetAncestor(window, GA_ROOT) };
        ids.contains(&(root.0 as usize))
    }

    pub fn covers(ids: &[usize], x: i32, y: i32) -> bool {
        let _dpi = PhysicalPixels::enter();
        // SAFETY: no preconditions.
        is_one_of(ids, unsafe { WindowFromPoint(POINT { x, y }) })
    }

    pub fn has_foreground(ids: &[usize]) -> bool {
        // SAFETY: no preconditions.
        is_one_of(ids, unsafe { GetForegroundWindow() })
    }

    pub fn cursor() -> Option<(i32, i32)> {
        let _dpi = PhysicalPixels::enter();
        let mut at = POINT::default();
        // SAFETY: `at` outlives the call.
        unsafe { GetCursorPos(&mut at) }.ok()?;
        Some((at.x, at.y))
    }
}

/// Asks the window server instead of AppKit, which answers on the main thread only.
#[cfg(target_os = "macos")]
mod platform {
    use objc2_app_kit::NSWindow;

    use crate::follow;
    use crate::mac::{capture::dict_i64, ffi::*};

    pub fn id(handle: usize) -> usize {
        // SAFETY: a live window on the main thread, as the caller promises.
        unsafe { (*(handle as *const NSWindow)).windowNumber() as usize }
    }

    /// The first answer of `pick` for the windows on the screen, from front to back.
    fn on_screen(pick: impl FnMut(CFDictionaryRef) -> Option<bool>) -> bool {
        let options = kCGWindowListOptionOnScreenOnly | kCGWindowListExcludeDesktopElements;
        // SAFETY: the list is released once nothing in it is used any more.
        unsafe {
            let windows = CGWindowListCopyWindowInfo(options, 0);
            if windows.is_null() {
                return false;
            }
            let found = (0..CFArrayGetCount(windows))
                .map(|i| CFArrayGetValueAtIndex(windows, i))
                .find_map(pick);
            CFRelease(windows);
            found.unwrap_or(false)
        }
    }

    fn is_one_of(ids: &[usize], window: CFDictionaryRef) -> bool {
        // SAFETY: a window's description, from `on_screen`.
        let number = unsafe { dict_i64(window, kCGWindowNumber) };
        number.is_some_and(|number| ids.contains(&(number as usize)))
    }

    /// Also where another window is in front, as overlays that let clicks through look the same.
    pub fn covers(ids: &[usize], x: i32, y: i32) -> bool {
        let (x, y) = (f64::from(x), f64::from(y));
        on_screen(|window| {
            if !is_one_of(ids, window) {
                return None;
            }
            let mut r = CGRect::default();
            // SAFETY: as above, and `r` outlives the call.
            let known = unsafe {
                let bounds = CFDictionaryGetValue(window, kCGWindowBounds);
                !bounds.is_null() && CGRectMakeWithDictionaryRepresentation(bounds, &mut r)
            };
            let inside = x >= r.origin.x.floor()
                && x < r.origin.x + r.size.width
                && y >= r.origin.y.floor()
                && y < r.origin.y + r.size.height;
            (known && inside).then_some(true)
        })
    }

    /// The first ordinary window is the active one, as in `follow`.
    /// The window server does not tell where the title bar is.
    pub fn is_handle(_: i32, _: i32) -> bool {
        false
    }

    pub fn has_foreground(ids: &[usize]) -> bool {
        on_screen(|window| {
            // SAFETY: as above.
            let layer = unsafe { dict_i64(window, kCGWindowLayer) };
            (layer == Some(0)).then(|| is_one_of(ids, window))
        })
    }

    pub fn cursor() -> Option<(i32, i32)> {
        follow::cursor().map(|at| (at.x.floor() as i32, at.y.floor() as i32))
    }
}

#[cfg(not(any(windows, target_os = "macos")))]
mod platform {
    pub fn id(handle: usize) -> usize {
        handle
    }
    pub fn covers(_: &[usize], _: i32, _: i32) -> bool {
        false
    }
    pub fn is_handle(_: i32, _: i32) -> bool {
        false
    }
    pub fn has_foreground(_: &[usize]) -> bool {
        false
    }
    pub fn cursor() -> Option<(i32, i32)> {
        None
    }
}

#[cfg(all(test, windows))]
mod tests {
    use iris_proto::hid::HidUsage;
    use windows::core::w;
    use windows::Win32::Foundation::HWND;
    use windows::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DestroyWindow, GetForegroundWindow, WS_CAPTION, WS_CHILD,
        WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_POPUP, WS_SYSMENU, WS_VISIBLE,
    };

    use super::*;
    use crate::displays::PhysicalPixels;

    #[test]
    fn remote_clicks_do_not_reach_a_protected_window() {
        const AT: i32 = -20_000;
        let _dpi = PhysicalPixels::enter();
        // Far from any display, so that nobody sees it and nothing covers it.
        let create = |style, parent: Option<HWND>| unsafe {
            let at = if parent.is_none() { AT } else { 0 };
            let extended = WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW;
            let class = w!("BUTTON");
            let style = style | WS_VISIBLE;
            CreateWindowExW(
                extended, class, None, style, at, at, 100, 100, parent, None, None, None,
            )
            .unwrap()
        };
        let window = create(WS_POPUP, None);
        // Clicks land on what is in the window.
        create(WS_CHILD, Some(window));
        let handle = window.0 as usize;
        let display = DisplayInfo {
            id: "d".into(),
            name: "d".into(),
            x: AT,
            y: AT,
            width: 200,
            height: 200,
            scale_factor: 1.0,
            is_primary: false,
        };
        let click = |at, down| {
            let to = InputEvent::MouseMoveAbs {
                x: at,
                y: at,
                display_gen: 0,
            };
            assert!(!blocks(&to, Some(&display)));
            let button = MouseButton::Left;
            blocks(&InputEvent::MouseButton { button, down }, None)
        };

        assert!(!click(0.25, true));
        register_protected_window(handle);
        assert!(click(0.25, true));
        assert!(blocks(&InputEvent::MouseScroll { dx: 0.0, dy: 1.0 }, None));
        assert!(!click(0.25, false));
        assert!(!click(0.75, true));
        assert!(point_is_protected(AT + 99, AT));
        assert!(!point_is_protected(AT + 100, AT));
        let (hid_usage, down) = (HidUsage::A, true);
        assert!(!blocks(&InputEvent::RawKey { hid_usage, down }, None));
        unregister_protected_window(handle);
        assert!(!click(0.25, true));
        unsafe { DestroyWindow(window) }.unwrap();
    }

    #[test]
    fn remote_users_move_only_windows_that_allow_it_and_only_by_the_title_bar() {
        const AT: i32 = -22_000;
        let _dpi = PhysicalPixels::enter();
        let extended = WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW;
        let style = WS_POPUP | WS_CAPTION | WS_SYSMENU | WS_VISIBLE;
        let class = w!("BUTTON");
        let window = unsafe {
            CreateWindowExW(
                extended, class, None, style, AT, AT, 300, 300, None, None, None, None,
            )
        }
        .unwrap();
        let handle = window.0 as usize;
        let display = DisplayInfo {
            id: "d".into(),
            name: "d".into(),
            x: AT,
            y: AT,
            width: 300,
            height: 300,
            scale_factor: 1.0,
            is_primary: false,
        };
        let blocked = |(x, y): (f32, f32), event: InputEvent| {
            let (x, y) = (x / 300., y / 300.);
            let to = InputEvent::MouseMoveAbs {
                x,
                y,
                display_gen: 0,
            };
            assert!(!blocks(&to, Some(&display)));
            blocks(&event, None)
        };
        let press = |button| InputEvent::MouseButton { button, down: true };
        let (title, close, content) = ((100., 12.), (287., 12.), (150., 200.));

        register_protected_window(handle);
        assert!(blocked(title, press(MouseButton::Left)));
        allow_moving(handle);
        assert!(!blocked(title, press(MouseButton::Left)));
        assert!(blocked(title, press(MouseButton::Right)));
        assert!(blocked(title, InputEvent::MouseScroll { dx: 0.0, dy: 1.0 }));
        assert!(blocked(close, press(MouseButton::Left)));
        assert!(blocked(content, press(MouseButton::Left)));
        unregister_protected_window(handle);
        unsafe { DestroyWindow(window) }.unwrap();
    }

    #[test]
    fn the_foreground_window_is_recognized() {
        let window = unsafe { GetForegroundWindow() };
        // There is none on a locked desktop.
        if !window.is_invalid() {
            assert!(platform::has_foreground(&[1, window.0 as usize]));
        }
        assert!(!platform::has_foreground(&[1]));
    }
}
