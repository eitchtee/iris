//! Gives this device's own cursor the look of the host's, so that it moves without delay.

use std::rc::Rc;

use gpui::CursorStyle;
use iris_input_capture::WindowHandle;
use iris_proto::protocol::{CursorShape, StandardCursor};

/// What the cursor is like over the picture.
#[derive(Default)]
pub(crate) enum Look {
    /// [`RemoteCursor::style`], which GPUI shows.
    #[default]
    Style,
    Hidden,
    /// One that GPUI doesn't have.
    Native(Rc<platform::Cursor>),
}

/// Follows the cursor of one connection's host.
#[derive(Default)]
pub(crate) struct RemoteCursor {
    look: Look,
    /// The last one that GPUI has. It stays set below a native cursor, because on macOS every
    /// change of it shows it.
    style: CursorStyle,
    /// The style came while the pointer may have been at rest.
    stale: bool,
    /// The custom ones that the host takes for known, the one used last at the end. `None` if
    /// unusable.
    known: Vec<(u64, Option<Rc<platform::Cursor>>)>,
    /// The native one that shows now, and where.
    applied: Option<(platform::Window, Rc<platform::Cursor>)>,
}

impl RemoteCursor {
    /// `scale` is that of the host's display.
    pub fn receive(&mut self, shape: CursorShape, scale: f32) {
        match shape {
            CursorShape::Hidden => self.look = Look::Hidden,
            CursorShape::Standard { cursor } => match platform::Cursor::system(cursor) {
                Some(cursor) => self.look = Look::Native(Rc::new(cursor)),
                None => self.set_style(style(cursor)),
            },
            CursorShape::Custom {
                hash,
                width,
                height,
                hotspot_x,
                hotspot_y,
                rgba,
            } => {
                let sides = 1..=CursorShape::MAX_SIDE;
                let usable = sides.contains(&width)
                    && sides.contains(&height)
                    && rgba.len() == (width * height * 4) as usize;
                let cursor = usable.then(|| {
                    let hotspot_x = hotspot_x.clamp(0, width as i32 - 1) as u32;
                    let hotspot_y = hotspot_y.clamp(0, height as i32 - 1) as u32;
                    let hotspot = (hotspot_x, hotspot_y);
                    platform::Cursor::new((width, height), hotspot, rgba, scale)
                });
                self.use_custom(hash, cursor.flatten().map(Rc::new));
            }
            CursorShape::Cached { hash } => {
                let known = self.known.iter().find(|(known, _)| *known == hash);
                let cursor = known.and_then(|(_, cursor)| cursor.clone());
                self.use_custom(hash, cursor);
            }
        }
    }

    fn use_custom(&mut self, hash: u64, cursor: Option<Rc<platform::Cursor>>) {
        self.known.retain(|(known, _)| *known != hash);
        self.known.push((hash, cursor.clone()));
        if self.known.len() > CursorShape::REMEMBERED {
            self.known.remove(0);
        }
        match cursor {
            Some(cursor) => self.look = Look::Native(cursor),
            None => self.set_style(CursorStyle::Arrow),
        }
    }

    fn set_style(&mut self, style: CursorStyle) {
        self.style = style;
        self.look = Look::Style;
        self.stale = true;
    }

    pub fn style(&self) -> CursorStyle {
        self.style
    }

    pub fn is_hidden(&self) -> bool {
        matches!(self.look, Look::Hidden)
    }

    /// Shows the native cursor, if there is one now. Call it only while the pointer is on the
    /// picture, on every move, and after changes.
    pub fn apply(&mut self, window: WindowHandle) {
        let stale = std::mem::take(&mut self.stale);
        if let Look::Native(cursor) = &self.look {
            let window = platform::Window::new(window);
            window.show(cursor);
            // Only now may the one before it be destroyed.
            self.applied = Some((window, cursor.clone()));
        } else if self.applied.is_some() {
            self.clear();
        } else if stale {
            platform::Window::new(window).refresh();
        }
    }

    /// Gives the cursor back to GPUI.
    pub fn clear(&mut self) {
        if let Some((window, _cursor)) = self.applied.take() {
            window.restore();
        }
    }

    #[cfg(test)]
    pub fn is_applied(&self) -> bool {
        self.applied.is_some()
    }
}

impl Drop for RemoteCursor {
    fn drop(&mut self) {
        self.clear();
    }
}

fn style(cursor: StandardCursor) -> CursorStyle {
    match cursor {
        // GPUI has nothing for the last two.
        StandardCursor::Arrow | StandardCursor::Move | StandardCursor::Wait => CursorStyle::Arrow,
        StandardCursor::IBeam => CursorStyle::IBeam,
        StandardCursor::Pointer => CursorStyle::PointingHand,
        StandardCursor::Crosshair => CursorStyle::Crosshair,
        StandardCursor::ResizeEw => CursorStyle::ResizeLeftRight,
        StandardCursor::ResizeNs => CursorStyle::ResizeUpDown,
        StandardCursor::ResizeNesw => CursorStyle::ResizeUpRightDownLeft,
        StandardCursor::ResizeNwse => CursorStyle::ResizeUpLeftDownRight,
        StandardCursor::NotAllowed => CursorStyle::OperationNotAllowed,
    }
}

#[cfg(windows)]
mod platform {
    use iris_input_capture::WindowHandle;
    use iris_proto::protocol::StandardCursor;
    use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
    use windows::Win32::Graphics::Gdi::{CreateBitmap, DeleteObject};
    use windows::Win32::UI::Shell::{DefSubclassProc, RemoveWindowSubclass, SetWindowSubclass};
    use windows::Win32::UI::WindowsAndMessaging::{
        CreateIconIndirect, DestroyIcon, LoadCursorW, PostMessageW, SetCursor, HCURSOR, HICON,
        HTCLIENT, ICONINFO, IDC_ARROW, IDC_SIZEALL, IDC_WAIT, WM_MOUSEMOVE, WM_NCDESTROY,
        WM_SETCURSOR,
    };

    pub struct Cursor {
        handle: HCURSOR,
        /// Not one of the system's.
        owned: bool,
    }

    impl Cursor {
        /// The system's own, for those that GPUI lacks.
        pub fn system(cursor: StandardCursor) -> Option<Self> {
            let id = match cursor {
                StandardCursor::Move => IDC_SIZEALL,
                StandardCursor::Wait => IDC_WAIT,
                _ => return None,
            };
            // SAFETY: the system owns its cursors.
            let handle = unsafe { LoadCursorW(None, id) }.ok()?;
            Some(Self {
                handle,
                owned: false,
            })
        }

        /// The pixels are straight RGBA.
        // shortcut: shown pixel for pixel, resize them if hosts with another scale look wrong.
        pub fn new(
            (width, height): (u32, u32),
            (x, y): (u32, u32),
            mut pixels: Vec<u8>,
            _scale: f32,
        ) -> Option<Self> {
            for pixel in pixels.as_chunks_mut::<4>().0 {
                pixel.swap(0, 2);
            }
            // Unused, as the colours have alpha. Its rows are whole 16-bit words.
            let mask = vec![0u8; (width.div_ceil(16) * 2 * height) as usize];
            let (w, h) = (width as i32, height as i32);
            // SAFETY: both buffers have as many bytes as the sizes and depths say. The cursor
            // gets copies of the bitmaps.
            let icon = unsafe {
                let color = CreateBitmap(w, h, 1, 32, Some(pixels.as_ptr().cast()));
                let mask = CreateBitmap(w, h, 1, 1, Some(mask.as_ptr().cast()));
                let icon = CreateIconIndirect(&ICONINFO {
                    fIcon: false.into(),
                    xHotspot: x,
                    yHotspot: y,
                    hbmMask: mask,
                    hbmColor: color,
                });
                let _ = DeleteObject(color.into());
                let _ = DeleteObject(mask.into());
                icon
            };
            Some(Self {
                handle: HCURSOR(icon.ok()?.0),
                owned: true,
            })
        }
    }

    impl Drop for Cursor {
        fn drop(&mut self) {
            if self.owned {
                // SAFETY: made by `new`, and no window shows it any more.
                let _ = unsafe { DestroyIcon(HICON(self.handle.0)) };
            }
        }
    }

    const SUBCLASS: usize = 0x4952_4953;

    /// GPUI sets its own cursor at every move. This comes first, so the two don't flicker.
    unsafe extern "system" fn keep_cursor(
        window: HWND,
        message: u32,
        wparam: WPARAM,
        lparam: LPARAM,
        id: usize,
        cursor: usize,
    ) -> LRESULT {
        // SAFETY: passes on what Windows gave. `restore` runs before the cursor is destroyed.
        unsafe {
            if message == WM_SETCURSOR && lparam.0 as u32 & 0xFFFF == HTCLIENT {
                SetCursor(Some(HCURSOR(cursor as _)));
                return LRESULT(1);
            }
            if message == WM_NCDESTROY {
                let _ = RemoveWindowSubclass(window, Some(keep_cursor), id);
            }
            DefSubclassProc(window, message, wparam, lparam)
        }
    }

    /// Must stay on the thread of the window.
    pub struct Window(Option<HWND>);

    impl Window {
        pub fn new(handle: WindowHandle) -> Self {
            Self(match handle {
                WindowHandle::WindowsHwnd(hwnd) => Some(HWND(hwnd as _)),
                _ => None,
            })
        }

        pub fn show(&self, cursor: &Cursor) {
            let Some(window) = self.0 else { return };
            // SAFETY: fails for a window that is gone.
            unsafe {
                let data = cursor.handle.0 as usize;
                let _ = SetWindowSubclass(window, Some(keep_cursor), SUBCLASS, data);
                SetCursor(Some(cursor.handle));
            }
        }

        pub fn restore(&self) {
            let Some(window) = self.0 else { return };
            // SAFETY: fails for a window that is gone.
            unsafe {
                let _ = RemoveWindowSubclass(window, Some(keep_cursor), SUBCLASS);
                // The one that shows may be about to be destroyed.
                SetCursor(LoadCursorW(None, IDC_ARROW).ok());
            }
            self.refresh();
        }

        /// GPUI sets a new style only once the pointer moves. This asks it to do that after the
        /// next frame, which has the style.
        pub fn refresh(&self) {
            let Some(window) = self.0 else { return };
            let over_picture = LPARAM((WM_MOUSEMOVE << 16 | HTCLIENT) as isize);
            // SAFETY: fails for a window that is gone.
            let _ = unsafe {
                PostMessageW(
                    Some(window),
                    WM_SETCURSOR,
                    WPARAM(window.0 as usize),
                    over_picture,
                )
            };
        }
    }
}

#[cfg(target_os = "macos")]
mod platform {
    use image::{ImageFormat, RgbaImage};
    use iris_input_capture::WindowHandle;
    use iris_proto::protocol::StandardCursor;
    use objc2::rc::Retained;
    use objc2::{msg_send, AllocAnyThread, ClassType};
    use objc2_app_kit::{NSCursor, NSImage, NSView};
    use objc2_foundation::{NSData, NSPoint, NSSize};

    pub struct Cursor(Retained<NSCursor>);

    impl Cursor {
        /// macOS has no public ones that GPUI lacks.
        pub fn system(_: StandardCursor) -> Option<Self> {
            None
        }

        /// The pixels are straight RGBA, `scale` of them to a point.
        pub fn new(
            (width, height): (u32, u32),
            (x, y): (u32, u32),
            pixels: Vec<u8>,
            scale: f32,
        ) -> Option<Self> {
            let mut png = std::io::Cursor::new(Vec::new());
            RgbaImage::from_raw(width, height, pixels)?
                .write_to(&mut png, ImageFormat::Png)
                .ok()?;
            let data = NSData::with_bytes(png.get_ref());
            let image = NSImage::initWithData(NSImage::alloc(), &data)?;
            // Also right for a scale that makes no sense.
            let points = |pixels: u32| f64::from(pixels) / f64::from(scale.clamp(1.0, 4.0));
            image.setSize(NSSize::new(points(width), points(height)));
            let hotspot = NSPoint::new(points(x), points(y));
            // SAFETY: returns a cursor or nil, for which the method of `NSCursor` panics.
            let cursor: Option<Retained<NSCursor>> =
                unsafe { msg_send![NSCursor::alloc(), initWithImage: &*image, hotSpot: hotspot] };
            cursor.map(Self)
        }
    }

    pub struct Window(Option<Retained<NSView>>);

    impl Window {
        pub fn new(handle: WindowHandle) -> Self {
            Self(match handle {
                // SAFETY: GPUI just gave the view of a window that is open.
                WindowHandle::MacOsNsView(view) => unsafe { Retained::retain(view as *mut NSView) },
                _ => None,
            })
        }

        pub fn show(&self, cursor: &Cursor) {
            if self.0.is_some() {
                cursor.0.set();
            }
        }

        pub fn restore(&self) {
            if self.0.is_some() {
                // SAFETY: returns a cursor or nil, for which the method of `NSCursor` panics.
                let arrow: Option<Retained<NSCursor>> =
                    unsafe { msg_send![NSCursor::class(), arrowCursor] };
                if let Some(arrow) = arrow {
                    arrow.set();
                }
            }
            self.refresh();
        }

        /// Makes AppKit set the cursor of GPUI's style again.
        pub fn refresh(&self) {
            if let Some(view) = &self.0 {
                if let Some(window) = view.window() {
                    window.invalidateCursorRectsForView(view);
                }
            }
        }
    }
}

#[cfg(not(any(windows, target_os = "macos")))]
mod platform {
    use iris_input_capture::WindowHandle;
    use iris_proto::protocol::StandardCursor;

    pub struct Cursor;

    impl Cursor {
        pub fn system(_: StandardCursor) -> Option<Self> {
            None
        }

        pub fn new(_: (u32, u32), _: (u32, u32), _: Vec<u8>, _: f32) -> Option<Self> {
            None
        }
    }

    pub struct Window;

    impl Window {
        pub fn new(_: WindowHandle) -> Self {
            Self
        }

        pub fn show(&self, _: &Cursor) {}

        pub fn restore(&self) {}

        pub fn refresh(&self) {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn custom(hash: u64) -> CursorShape {
        CursorShape::Custom {
            hash,
            width: 17,
            height: 3,
            hotspot_x: 99,
            hotspot_y: -1,
            rgba: vec![200; 17 * 3 * 4],
        }
    }

    fn native(cursor: &RemoteCursor) -> Option<Rc<platform::Cursor>> {
        match &cursor.look {
            Look::Native(cursor) => Some(cursor.clone()),
            _ => None,
        }
    }

    #[test]
    fn standard_cursors_use_the_styles_of_gpui() {
        let mut cursor = RemoteCursor::default();
        for (standard, style) in [
            (StandardCursor::IBeam, CursorStyle::IBeam),
            (
                StandardCursor::ResizeNesw,
                CursorStyle::ResizeUpRightDownLeft,
            ),
            (
                StandardCursor::ResizeNwse,
                CursorStyle::ResizeUpLeftDownRight,
            ),
            (StandardCursor::Arrow, CursorStyle::Arrow),
        ] {
            cursor.receive(CursorShape::Standard { cursor: standard }, 1.0);
            assert_eq!(cursor.style(), style);
            assert!(matches!(cursor.look, Look::Style));
        }
    }

    #[cfg(any(windows, target_os = "macos"))]
    #[test]
    fn custom_cursors_come_back_by_hash_until_forgotten() {
        let mut cursor = RemoteCursor::default();
        cursor.receive(custom(0), 1.0);
        let first = native(&cursor).unwrap();
        for hash in 1..CursorShape::REMEMBERED as u64 {
            cursor.receive(custom(hash), 1.0);
        }
        cursor.receive(CursorShape::Cached { hash: 0 }, 1.0);
        assert!(Rc::ptr_eq(&native(&cursor).unwrap(), &first));
        // The host forgets 1 here, and not 0, which was used after it.
        cursor.receive(custom(1000), 1.0);
        cursor.receive(CursorShape::Cached { hash: 1 }, 1.0);
        assert!(native(&cursor).is_none());
        cursor.receive(CursorShape::Cached { hash: 0 }, 1.0);
        assert!(native(&cursor).is_some());
        assert_eq!(cursor.known.len(), CursorShape::REMEMBERED);
    }

    #[test]
    fn malformed_cursors_show_the_arrow() {
        let mut cursor = RemoteCursor::default();
        for (width, height, length) in [
            (0, 0, 0),
            (2, 2, 15),
            (129, 1, 129 * 4),
            (u32::MAX, u32::MAX, 4),
        ] {
            cursor.receive(CursorShape::Hidden, 1.0);
            assert!(cursor.is_hidden());
            let shape = CursorShape::Custom {
                hash: 1,
                width,
                height,
                hotspot_x: 0,
                hotspot_y: 0,
                rgba: vec![0; length],
            };
            cursor.receive(shape, 1.0);
            assert!(matches!(cursor.look, Look::Style));
            assert_eq!(cursor.style(), CursorStyle::Arrow);
        }
    }

    #[cfg(windows)]
    #[test]
    fn a_window_keeps_the_native_cursor_until_it_is_cleared() {
        use windows::core::w;
        use windows::Win32::Foundation::{LPARAM, WPARAM};
        use windows::Win32::UI::WindowsAndMessaging::{
            CreateWindowExW, DestroyWindow, GetCursor, LoadCursorW, SendMessageW, HTCLIENT, HTTOP,
            IDC_ARROW, WINDOW_EX_STYLE, WM_SETCURSOR, WS_OVERLAPPED,
        };

        // Never shown.
        let style = WINDOW_EX_STYLE::default();
        let window = unsafe {
            CreateWindowExW(
                style,
                w!("STATIC"),
                None,
                WS_OVERLAPPED,
                0,
                0,
                9,
                9,
                None,
                None,
                None,
                None,
            )
        }
        .unwrap();
        // What the pointer looks like after a move over this part of the window.
        let moved_over = |part: u32| unsafe {
            let (wparam, lparam) = (WPARAM(window.0 as usize), LPARAM(part as isize));
            SendMessageW(window, WM_SETCURSOR, Some(wparam), Some(lparam));
            GetCursor()
        };
        let arrow = unsafe { LoadCursorW(None, IDC_ARROW) }.unwrap();
        let handle = WindowHandle::WindowsHwnd(window.0 as isize);

        let mut cursor = RemoteCursor::default();
        cursor.receive(custom(1), 1.0);
        cursor.apply(handle);
        let first = unsafe { GetCursor() };
        assert_ne!(first, arrow);
        assert_eq!(moved_over(HTCLIENT), first);
        assert_ne!(moved_over(HTTOP), first);
        cursor.receive(custom(2), 1.0);
        cursor.apply(handle);
        let second = moved_over(HTCLIENT);
        assert!(second != first && second != arrow);

        let cursor_shape = CursorShape::Standard {
            cursor: StandardCursor::IBeam,
        };
        cursor.receive(cursor_shape, 1.0);
        cursor.apply(handle);
        assert_eq!(unsafe { GetCursor() }, arrow);
        assert_ne!(moved_over(HTCLIENT), second);
        unsafe { DestroyWindow(window) }.unwrap();
    }
}
