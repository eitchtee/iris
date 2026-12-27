//! Blacks out this computer's own displays, but not what is captured from them.

/// Covers the displays there are now until it is dropped. Input goes to the windows below.
///
/// The mouse pointer stays visible, and so do the few windows that the system puts in front of all
/// others, such as Windows' Start menu. Windows' secure desktop, with the lock screen and UAC
/// prompts, isn't covered either.
pub struct PrivacyScreenGuard {
    _overlay: os::Overlay,
}

impl PrivacyScreenGuard {
    pub fn acquire() -> Result<Self, String> {
        if !privacy_screen_available() {
            return Err("this computer cannot hide its screen from the people at it".into());
        }
        os::Overlay::open().map(|overlay| Self { _overlay: overlay })
    }
}

/// Whether [`PrivacyScreenGuard::acquire`] can work here.
pub fn privacy_screen_available() -> bool {
    os::available()
}

#[cfg(target_os = "macos")]
pub(crate) use os::window_ids;

#[cfg(windows)]
mod os {
    use std::{
        sync::mpsc::{channel, Sender},
        thread::{self, JoinHandle},
    };

    use windows::core::w;
    use windows::Wdk::System::SystemServices::RtlGetVersion;
    use windows::Win32::Foundation::{COLORREF, ERROR_CLASS_ALREADY_EXISTS, HWND, LPARAM, WPARAM};
    use windows::Win32::Foundation::{LRESULT, RECT};
    use windows::Win32::Graphics::Gdi::{GetStockObject, BLACK_BRUSH, HBRUSH};
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::System::SystemInformation::OSVERSIONINFOW;
    use windows::Win32::System::Threading::GetCurrentThreadId;
    use windows::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetMessageW,
        GetSystemMetrics, PostThreadMessageW, RegisterClassW, SetLayeredWindowAttributes, SetTimer,
        SetWindowDisplayAffinity, SetWindowPos, ShowWindow, HWND_TOPMOST, LWA_ALPHA, MSG,
        SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN,
        SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SW_SHOWNOACTIVATE, WDA_EXCLUDEFROMCAPTURE, WM_QUIT,
        WM_TIMER, WNDCLASSW, WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST,
        WS_EX_TRANSPARENT, WS_POPUP,
    };

    use crate::displays::PhysicalPixels;

    /// How often it goes in front of other topmost windows, which may have opened since.
    const RAISE_MS: u32 = 250;

    /// Windows 10 2004. Before it, captures show the window as a black area.
    pub fn available() -> bool {
        let mut version = OSVERSIONINFOW {
            dwOSVersionInfoSize: size_of::<OSVERSIONINFOW>() as u32,
            ..Default::default()
        };
        // SAFETY: `version` has the size that it gives.
        unsafe { RtlGetVersion(&mut version) }.is_ok() && version.dwBuildNumber >= 19041
    }

    /// A window belongs to the thread that made it, so it gets one of its own.
    pub struct Overlay {
        thread_id: u32,
        thread: Option<JoinHandle<()>>,
        #[cfg(test)]
        pub window: usize,
    }

    impl Overlay {
        pub fn open() -> Result<Self, String> {
            Self::over(|| unsafe {
                let (x, y) = (
                    GetSystemMetrics(SM_XVIRTUALSCREEN),
                    GetSystemMetrics(SM_YVIRTUALSCREEN),
                );
                RECT {
                    left: x,
                    top: y,
                    right: x + GetSystemMetrics(SM_CXVIRTUALSCREEN),
                    bottom: y + GetSystemMetrics(SM_CYVIRTUALSCREEN),
                }
            })
        }

        /// `area` is asked for physical pixels.
        pub fn over(area: fn() -> RECT) -> Result<Self, String> {
            let (opened, window) = channel();
            let thread = thread::Builder::new()
                .name("privacy-screen".into())
                .spawn(move || run(area, &opened))
                .map_err(|e| e.to_string())?;
            let (thread_id, _window) = window
                .recv()
                .unwrap_or_else(|_| Err("its thread panicked".into()))?;
            Ok(Self {
                thread_id,
                thread: Some(thread),
                #[cfg(test)]
                window: _window,
            })
        }
    }

    impl Drop for Overlay {
        fn drop(&mut self) {
            // SAFETY: no preconditions. The thread is still there, as nobody has joined it.
            if let Err(e) =
                unsafe { PostThreadMessageW(self.thread_id, WM_QUIT, WPARAM(0), LPARAM(0)) }
            {
                // It has ended, and its window with it.
                log::warn!("the privacy screen was gone already: {e}");
            }
            if let Some(thread) = self.thread.take() {
                let _ = thread.join();
            }
        }
    }

    fn run(area: fn() -> RECT, opened: &Sender<Result<(u32, usize), String>>) {
        let _dpi = PhysicalPixels::enter();
        // SAFETY: the window stays on this thread, which destroys it.
        unsafe {
            let window = match create(area()) {
                Ok(window) => window,
                Err(e) => {
                    let _ = opened.send(Err(e.to_string()));
                    return;
                }
            };
            let _ = opened.send(Ok((GetCurrentThreadId(), window.0 as usize)));
            let mut message = MSG::default();
            // 0 for `WM_QUIT`, and -1 for an error.
            while GetMessageW(&mut message, None, 0, 0).0 > 0 {
                if message.message == WM_TIMER {
                    raise(window);
                }
                DispatchMessageW(&message);
            }
            let _ = DestroyWindow(window);
        }
    }

    unsafe fn raise(window: HWND) {
        let keep = SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE;
        let _ = SetWindowPos(window, Some(HWND_TOPMOST), 0, 0, 0, 0, keep);
    }

    unsafe fn create(area: RECT) -> windows::core::Result<HWND> {
        unsafe extern "system" fn procedure(
            window: HWND,
            message: u32,
            w: WPARAM,
            l: LPARAM,
        ) -> LRESULT {
            DefWindowProcW(window, message, w, l)
        }

        let instance = GetModuleHandleW(None)?.into();
        let class = WNDCLASSW {
            lpfnWndProc: Some(procedure),
            hInstance: instance,
            hbrBackground: HBRUSH(GetStockObject(BLACK_BRUSH).0),
            lpszClassName: w!("IrisPrivacyScreen"),
            ..Default::default()
        };
        if RegisterClassW(&class) == 0 {
            let error = windows::core::Error::from_win32();
            if error.code() != ERROR_CLASS_ALREADY_EXISTS.to_hresult() {
                return Err(error);
            }
        }
        let window = CreateWindowExW(
            // Clicks reach the windows of other programs below only if it is also layered.
            WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
            class.lpszClassName,
            None,
            WS_POPUP,
            area.left,
            area.top,
            area.right - area.left,
            area.bottom - area.top,
            None,
            None,
            Some(instance),
            None,
        )?;
        // Hidden until now, so that no picture has it.
        let ready = SetLayeredWindowAttributes(window, COLORREF(0), 255, LWA_ALPHA)
            .and_then(|()| SetWindowDisplayAffinity(window, WDA_EXCLUDEFROMCAPTURE));
        if let Err(e) = ready {
            let _ = DestroyWindow(window);
            return Err(e);
        }
        let _ = ShowWindow(window, SW_SHOWNOACTIVATE);
        if SetTimer(Some(window), 1, RAISE_MS, None) == 0 {
            log::warn!("other windows may cover the privacy screen");
        }
        Ok(window)
    }
}

/// AppKit works on the main thread only, which serves its queue only in a program with a user
/// interface.
#[cfg(target_os = "macos")]
mod os {
    use std::sync::{
        atomic::{AtomicBool, Ordering},
        mpsc::channel,
        Arc, Once,
    };
    use std::time::Duration;

    use dispatch2::{DispatchQueue, MainThreadBound};
    use objc2::{rc::Retained, MainThreadMarker};
    use objc2_app_kit::{
        NSBackingStoreType, NSColor, NSScreen, NSScreenSaverWindowLevel, NSWindow,
        NSWindowCollectionBehavior, NSWindowSharingType, NSWindowStyleMask,
    };
    use parking_lot::Mutex;

    /// Of all overlays that show.
    static IDS: Mutex<Vec<u32>> = Mutex::new(Vec::new());

    /// The windows that captures must leave out themselves: since macOS 15.4, ScreenCaptureKit
    /// ignores that they aren't shared.
    pub fn window_ids() -> Vec<u32> {
        IDS.lock().clone()
    }

    pub fn available() -> bool {
        // It can't answer while it waits here.
        if MainThreadMarker::new().is_some() {
            return true;
        }
        static SERVED: AtomicBool = AtomicBool::new(false);
        static ASKED: Once = Once::new();
        // Once is enough: if the main thread was only busy, it still answers later.
        ASKED.call_once(|| {
            let (sender, served) = channel();
            DispatchQueue::main().exec_async(move || {
                SERVED.store(true, Ordering::Relaxed);
                let _ = sender.send(());
            });
            let _ = served.recv_timeout(Duration::from_millis(100));
        });
        SERVED.load(Ordering::Relaxed)
    }

    type Windows = Arc<Mutex<Option<MainThreadBound<Vec<Retained<NSWindow>>>>>>;

    pub struct Overlay(Windows);

    impl Overlay {
        pub fn open() -> Result<Self, String> {
            // Closes the windows also if they come too late, because the queue keeps the order.
            let overlay = Self(Windows::default());
            let windows = overlay.0.clone();
            let (sender, opened) = channel();
            DispatchQueue::main().exec_async(move || {
                let Some(main) = MainThreadMarker::new() else {
                    return;
                };
                let covers: Vec<_> = NSScreen::screens(main)
                    .iter()
                    .map(|screen| cover(&screen, main))
                    .collect();
                IDS.lock().extend(covers.iter().map(|w| id(w)));
                let _ = sender.send(covers.len());
                *windows.lock() = Some(MainThreadBound::new(covers, main));
            });
            match opened.recv_timeout(Duration::from_secs(1)) {
                Ok(0) => Err("there is no screen to cover".into()),
                Ok(_) => Ok(overlay),
                Err(_) => Err("the main thread does not answer".into()),
            }
        }
    }

    impl Drop for Overlay {
        fn drop(&mut self) {
            let windows = self.0.clone();
            DispatchQueue::main().exec_async(move || {
                let Some(main) = MainThreadMarker::new() else {
                    return;
                };
                let Some(covers) = windows.lock().take() else {
                    return;
                };
                for window in covers.into_inner(main) {
                    let gone = id(&window);
                    window.close();
                    IDS.lock().retain(|id| *id != gone);
                }
            });
        }
    }

    fn id(window: &NSWindow) -> u32 {
        window.windowNumber() as u32
    }

    fn cover(screen: &NSScreen, main: MainThreadMarker) -> Retained<NSWindow> {
        // SAFETY: a new window, which isn't released when it closes because `Retained` does that.
        let window = unsafe {
            let window = NSWindow::initWithContentRect_styleMask_backing_defer(
                main.alloc(),
                screen.frame(),
                NSWindowStyleMask::Borderless,
                NSBackingStoreType::Buffered,
                false,
            );
            window.setReleasedWhenClosed(false);
            window.setLevel(NSScreenSaverWindowLevel);
            window
        };
        window.setOpaque(true);
        window.setHasShadow(false);
        window.setBackgroundColor(Some(&NSColor::blackColor()));
        window.setIgnoresMouseEvents(true);
        window.setSharingType(NSWindowSharingType::None);
        // On every space, also those of fullscreen apps.
        window.setCollectionBehavior(
            NSWindowCollectionBehavior::CanJoinAllSpaces
                | NSWindowCollectionBehavior::Stationary
                | NSWindowCollectionBehavior::FullScreenAuxiliary
                | NSWindowCollectionBehavior::IgnoresCycle,
        );
        window.orderFrontRegardless();
        window
    }
}

#[cfg(not(any(windows, target_os = "macos")))]
mod os {
    pub struct Overlay;

    impl Overlay {
        pub fn open() -> Result<Self, String> {
            Err("not supported on this OS".into())
        }
    }

    pub fn available() -> bool {
        false
    }
}

/// With small overlays, so that whoever runs them can go on working.
#[cfg(all(test, windows))]
mod tests {
    use windows::Win32::Foundation::{HWND, POINT, RECT};
    use windows::Win32::UI::WindowsAndMessaging::{
        GetWindowDisplayAffinity, IsWindow, IsWindowVisible, WindowFromPoint,
        WDA_EXCLUDEFROMCAPTURE,
    };

    use super::*;
    use crate::displays::PhysicalPixels;

    const SIDE: i32 = 64;

    fn corner() -> RECT {
        RECT {
            right: SIDE,
            bottom: SIDE,
            ..Default::default()
        }
    }

    #[test]
    fn it_is_left_out_of_captures_lets_clicks_through_and_goes_when_dropped() {
        if !privacy_screen_available() {
            return;
        }
        let overlay = os::Overlay::over(corner).unwrap();
        let window = HWND(overlay.window as _);
        let _dpi = PhysicalPixels::enter();
        unsafe {
            let mut affinity = 0;
            GetWindowDisplayAffinity(window, &mut affinity).unwrap();
            assert_eq!(affinity, WDA_EXCLUDEFROMCAPTURE.0);
            assert!(IsWindowVisible(window).as_bool());
            let middle = POINT {
                x: SIDE / 2,
                y: SIDE / 2,
            };
            assert_ne!(WindowFromPoint(middle), window);
        }
        // Another one works at the same time, and doesn't end with this one.
        let second = os::Overlay::over(corner).unwrap();
        drop(overlay);
        unsafe {
            assert!(!IsWindow(Some(window)).as_bool());
            assert!(IsWindow(Some(HWND(second.window as _))).as_bool());
        }
    }

    #[test]
    #[ignore = "needs a desktop that is not locked"]
    fn captures_show_what_is_below() {
        use crate::live_capture::{Image, ScreenCapturer};
        use windows::core::w;
        use windows::Win32::Graphics::Gdi::UpdateWindow;
        use windows::Win32::UI::WindowsAndMessaging::{
            CreateWindowExW, DestroyWindow, WINDOW_STYLE, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW,
            WS_EX_TOPMOST, WS_POPUP, WS_VISIBLE,
        };

        /// How bright the middle of the corner is.
        fn brightness(capturer: &mut ScreenCapturer, display: &str) -> u8 {
            std::thread::sleep(std::time::Duration::from_millis(500));
            // The next frame shows all of the display, even if nothing on it changes.
            capturer.switch_display(display).unwrap();
            let frame = (0..200)
                .find_map(|_| capturer.next_frame().unwrap())
                .expect("a frame");
            // Pictures may be smaller than the display.
            let at = SIDE as usize / 4;
            match frame.image {
                Image::Bgra { pixels, stride } => pixels[at * stride + at * 4],
                Image::Gpu(picture) => {
                    let (width, height) = (frame.width as usize, frame.height as usize);
                    let mut nv12 = vec![0; width * height * 3 / 2];
                    picture.read(&mut nv12).unwrap();
                    nv12[at * width + at]
                }
            }
        }

        let _dpi = PhysicalPixels::enter();
        const SS_WHITERECT: WINDOW_STYLE = WINDOW_STYLE(6);
        let white = unsafe {
            CreateWindowExW(
                WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
                w!("STATIC"),
                None,
                WS_POPUP | WS_VISIBLE | SS_WHITERECT,
                0,
                0,
                SIDE,
                SIDE,
                None,
                None,
                None,
                None,
            )
            .unwrap()
        };
        // Nobody here handles messages, so it has to paint now.
        assert!(unsafe { UpdateWindow(white) }.as_bool());
        let display = crate::displays::list_displays().unwrap().remove(0);
        let mut capturer = ScreenCapturer::new(&display.id).unwrap();
        assert!(brightness(&mut capturer, &display.id) > 200);
        let overlay = os::Overlay::over(corner).unwrap();
        assert!(brightness(&mut capturer, &display.id) > 200);
        drop(overlay);
        unsafe { DestroyWindow(white) }.unwrap();
    }
}
