//! What the mouse cursor looks like, and what to tell a client about it.

use iris_proto::protocol::CursorShape;
#[cfg(any(windows, target_os = "macos"))]
use iris_proto::protocol::StandardCursor;

/// Picks what one client has to be told.
#[derive(Debug, Default)]
pub struct CursorShapeTracker {
    /// As last sent, with [`CursorShape::Cached`] for custom ones.
    last: Option<CursorShape>,
    /// Hashes of the custom cursors that the client remembers, the one used last at the end.
    known: Vec<u64>,
}

impl CursorShapeTracker {
    /// Takes a new sample. Returns what to send, if the cursor changed.
    pub fn update(&mut self, sample: CursorShape) -> Option<CursorShape> {
        let brief = match sample {
            CursorShape::Custom { hash, .. } => CursorShape::Cached { hash },
            ref other => other.clone(),
        };
        if self.last.as_ref() == Some(&brief) {
            return None;
        }
        self.last = Some(brief.clone());
        let CursorShape::Cached { hash } = brief else {
            return Some(sample);
        };
        let before = self.known.len();
        self.known.retain(|known| *known != hash);
        let is_known = self.known.len() < before;
        self.known.push(hash);
        if self.known.len() > CursorShape::REMEMBERED {
            self.known.remove(0);
        }
        Some(if is_known { brief } else { sample })
    }
}

/// What the cursor looks like now. `None` if this platform can't tell.
pub fn sample_cursor_shape() -> Option<CursorShape> {
    #[cfg(any(windows, target_os = "macos"))]
    return Some(platform::sample());
    #[cfg(not(any(windows, target_os = "macos")))]
    None
}

#[cfg(any(windows, target_os = "macos"))]
const ARROW: CursorShape = CursorShape::Standard {
    cursor: StandardCursor::Arrow,
};

/// A custom cursor from straight RGBA. Programs also hide the cursor with an invisible one.
#[cfg(any(windows, target_os = "macos"))]
fn custom(width: usize, height: usize, hotspot: (i32, i32), rgba: Vec<u8>) -> CursorShape {
    if rgba.chunks_exact(4).all(|pixel| pixel[3] == 0) {
        return CursorShape::Hidden;
    }
    // Every `step`th pixel of cursors that are too large.
    let step = width.max(height).div_ceil(CursorShape::MAX_SIDE as usize);
    let (width, height, rgba) = if step > 1 {
        let rows = rgba.chunks_exact(width * 4).step_by(step);
        let pixels = rows.flat_map(|row| row.chunks_exact(4).step_by(step).flatten());
        let rgba = pixels.copied().collect();
        (width.div_ceil(step), height.div_ceil(step), rgba)
    } else {
        (width, height, rgba)
    };
    let (width, height) = (width as u32, height as u32);
    let hotspot_x = hotspot.0 / step as i32;
    let hotspot_y = hotspot.1 / step as i32;

    // FNV-1a.
    let head = [width, height, hotspot_x as u32, hotspot_y as u32].map(u32::to_le_bytes);
    let bytes = head.iter().flatten().chain(&rgba);
    let hash = bytes.fold(0xcbf2_9ce4_8422_2325, |hash: u64, byte| {
        (hash ^ u64::from(*byte)).wrapping_mul(0x0100_0000_01b3)
    });
    CursorShape::Custom {
        hash,
        width,
        height,
        hotspot_x,
        hotspot_y,
        rgba,
    }
}

#[cfg(windows)]
mod platform {
    use super::{custom, CursorShape, StandardCursor, ARROW};
    use crate::win::desktop::cursor_image;
    use windows::Win32::UI::WindowsAndMessaging::{
        GetCursorInfo, GetSystemMetrics, LoadCursorW, CURSORINFO, CURSOR_SHOWING,
        CURSOR_SUPPRESSED, HCURSOR, HICON, IDC_APPSTARTING, IDC_ARROW, IDC_CROSS, IDC_HAND,
        IDC_IBEAM, IDC_NO, IDC_SIZEALL, IDC_SIZENESW, IDC_SIZENS, IDC_SIZENWSE, IDC_SIZEWE,
        IDC_WAIT, SM_MOUSEPRESENT,
    };

    pub fn sample() -> CursorShape {
        let mut info = CURSORINFO {
            cbSize: size_of::<CURSORINFO>() as u32,
            ..Default::default()
        };
        // Fails while the secure desktop is showing.
        if unsafe { GetCursorInfo(&mut info) }.is_err() {
            return ARROW;
        }
        if info.flags.0 & CURSOR_SHOWING.0 == 0 {
            // Windows itself hides it after touch input and on machines without a mouse. The
            // client has a pointer all the same.
            let by_windows = info.flags.0 & CURSOR_SUPPRESSED.0 != 0
                || unsafe { GetSystemMetrics(SM_MOUSEPRESENT) } == 0;
            if !by_windows {
                return CursorShape::Hidden;
            }
            if info.hCursor.is_invalid() {
                return ARROW;
            }
        }
        shape(info.hCursor)
    }

    pub(super) fn shape(cursor: HCURSOR) -> CursorShape {
        if cursor.is_invalid() {
            return CursorShape::Hidden;
        }
        if let Some(cursor) = standard(cursor) {
            return CursorShape::Standard { cursor };
        }
        match cursor_image(HICON(cursor.0)) {
            Some((width, height, x, y, rgba)) => custom(width, height, (x as i32, y as i32), rgba),
            // Its program has just destroyed it.
            None => ARROW,
        }
    }

    /// All programs share the handles of the system's cursors.
    fn standard(cursor: HCURSOR) -> Option<StandardCursor> {
        [
            (IDC_ARROW, StandardCursor::Arrow),
            (IDC_IBEAM, StandardCursor::IBeam),
            (IDC_HAND, StandardCursor::Pointer),
            (IDC_CROSS, StandardCursor::Crosshair),
            (IDC_SIZEWE, StandardCursor::ResizeEw),
            (IDC_SIZENS, StandardCursor::ResizeNs),
            (IDC_SIZENESW, StandardCursor::ResizeNesw),
            (IDC_SIZENWSE, StandardCursor::ResizeNwse),
            (IDC_SIZEALL, StandardCursor::Move),
            (IDC_NO, StandardCursor::NotAllowed),
            (IDC_WAIT, StandardCursor::Wait),
            (IDC_APPSTARTING, StandardCursor::Wait),
        ]
        .into_iter()
        .find(|(id, _)| unsafe { LoadCursorW(None, *id) }.is_ok_and(|system| system == cursor))
        .map(|(_, standard)| standard)
    }
}

#[cfg(target_os = "macos")]
mod platform {
    use super::{custom, CursorShape, StandardCursor, ARROW};
    use crate::mac::{desktop::render, ffi::CGMainDisplayID, native_scale};
    use objc2::{msg_send, rc::Retained, ClassType};
    use objc2_app_kit::NSCursor;
    use parking_lot::Mutex;

    #[link(name = "CoreGraphics", kind = "framework")]
    extern "C" {
        fn CGCursorIsVisible() -> u32;
    }

    /// The system's own cursors as they look at one scale.
    struct Standards {
        scale: f64,
        looks: Vec<(CursorShape, StandardCursor)>,
    }

    static STANDARDS: Mutex<Option<Standards>> = Mutex::new(None);

    #[allow(deprecated)]
    pub fn sample() -> CursorShape {
        if unsafe { CGCursorIsVisible() } == 0 {
            return CursorShape::Hidden;
        }
        objc2::rc::autoreleasepool(|_| {
            // shortcut: the main display's scale, use that of the cursor's display if custom
            // cursors have the wrong size on mixed displays.
            let scale = native_scale(unsafe { CGMainDisplayID() });
            let cursor = NSCursor::currentSystemCursor();
            let Some(shape) = cursor.and_then(|cursor| look(&cursor, scale)) else {
                return ARROW;
            };
            let mut standards = STANDARDS.lock();
            let cursors = standard_cursors();
            // Again while some are missing, as AppKit may have them later.
            let usable = |s: &Standards| s.scale == scale && s.looks.len() == cursors.len();
            if !standards.as_ref().is_some_and(usable) {
                let looks = cursors
                    .into_iter()
                    .filter_map(|(cursor, standard)| {
                        Some((look(cursor.as_deref()?, scale)?, standard))
                    })
                    .collect();
                *standards = Some(Standards { scale, looks });
            }
            let looks = standards.iter().flat_map(|s| &s.looks);
            match looks.into_iter().find(|(look, _)| *look == shape) {
                Some((_, cursor)) => CursorShape::Standard { cursor: *cursor },
                None => shape,
            }
        })
    }

    fn look(cursor: &NSCursor, scale: f64) -> Option<CursorShape> {
        let (width, height, rgba) = render(cursor, scale)?;
        let hotspot = cursor.hotSpot();
        let pixels = |points: f64| (points * scale).round() as i32;
        let hotspot = (pixels(hotspot.x), pixels(hotspot.y));
        Some(custom(width, height, hotspot, rgba))
    }

    /// Those with a public name. Others, as for diagonal resizing, are sent as pictures.
    ///
    /// AppKit can return nil without a full GUI session, and the methods of `NSCursor` in
    /// `objc2_app_kit` panic then.
    fn standard_cursors() -> [(Option<Retained<NSCursor>>, StandardCursor); 7] {
        let class = NSCursor::class();
        // SAFETY: these class methods take nothing and return a cursor or nil.
        unsafe {
            [
                (msg_send![class, arrowCursor], StandardCursor::Arrow),
                (msg_send![class, IBeamCursor], StandardCursor::IBeam),
                (
                    msg_send![class, pointingHandCursor],
                    StandardCursor::Pointer,
                ),
                (msg_send![class, crosshairCursor], StandardCursor::Crosshair),
                (
                    msg_send![class, resizeLeftRightCursor],
                    StandardCursor::ResizeEw,
                ),
                (
                    msg_send![class, resizeUpDownCursor],
                    StandardCursor::ResizeNs,
                ),
                (
                    msg_send![class, operationNotAllowedCursor],
                    StandardCursor::NotAllowed,
                ),
            ]
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn picture(hash: u64) -> CursorShape {
        CursorShape::Custom {
            hash,
            width: 1,
            height: 1,
            hotspot_x: 0,
            hotspot_y: 0,
            rgba: vec![255; 4],
        }
    }

    fn cached(hash: u64) -> CursorShape {
        CursorShape::Cached { hash }
    }

    #[test]
    fn only_changes_are_sent_and_pictures_only_once() {
        let mut tracker = CursorShapeTracker::default();
        let hidden = CursorShape::Hidden;
        for (sample, sent) in [
            (hidden.clone(), Some(hidden.clone())),
            (hidden.clone(), None),
            (picture(1), Some(picture(1))),
            (picture(1), None),
            (picture(2), Some(picture(2))),
            (picture(1), Some(cached(1))),
            (picture(1), None),
            (hidden.clone(), Some(hidden)),
            (picture(1), Some(cached(1))),
        ] {
            assert_eq!(tracker.update(sample), sent);
        }
    }

    #[test]
    fn the_picture_unused_for_longest_is_sent_again() {
        let mut tracker = CursorShapeTracker::default();
        let limit = CursorShape::REMEMBERED as u64;
        for hash in 0..limit {
            assert_eq!(tracker.update(picture(hash)), Some(picture(hash)));
        }
        // Now 1 is the oldest.
        assert_eq!(tracker.update(picture(0)), Some(cached(0)));
        assert_eq!(tracker.update(picture(limit)), Some(picture(limit)));
        assert_eq!(tracker.update(picture(0)), Some(cached(0)));
        assert_eq!(tracker.update(picture(2)), Some(cached(2)));
        assert_eq!(tracker.update(picture(1)), Some(picture(1)));
    }

    #[cfg(any(windows, target_os = "macos"))]
    #[test]
    fn large_pictures_shrink_and_invisible_ones_hide() {
        let shape = custom(300, 150, (299, 30), vec![9; 300 * 150 * 4]);
        let CursorShape::Custom {
            width,
            height,
            hotspot_x,
            hotspot_y,
            rgba,
            hash,
        } = shape
        else {
            panic!("{shape:?}");
        };
        assert_eq!((width, height, hotspot_x, hotspot_y), (100, 50, 99, 10));
        assert_eq!(rgba, vec![9; 100 * 50 * 4]);
        let CursorShape::Custom { hash: moved, .. } =
            custom(100, 50, (0, 10), vec![9; 100 * 50 * 4])
        else {
            panic!("not custom");
        };
        assert_ne!(hash, moved);
        assert_eq!(custom(1, 1, (0, 0), vec![9, 9, 9, 0]), CursorShape::Hidden);
    }

    #[cfg(windows)]
    #[test]
    fn windows_cursors_are_recognised_or_copied() {
        use super::platform::shape;
        use windows::Win32::Graphics::Gdi::{CreateBitmap, DeleteObject};
        use windows::Win32::UI::WindowsAndMessaging::{
            CreateIconIndirect, DestroyIcon, LoadCursorW, HCURSOR, ICONINFO, IDC_SIZENESW,
        };

        assert_eq!(shape(HCURSOR::default()), CursorShape::Hidden);
        let system = unsafe { LoadCursorW(None, IDC_SIZENESW) }.unwrap();
        let cursor = StandardCursor::ResizeNesw;
        assert_eq!(shape(system), CursorShape::Standard { cursor });

        // Half transparent red, in BGRA.
        let color = [0u8, 0, 255, 128].repeat(32 * 32);
        let icon = unsafe {
            let color = CreateBitmap(32, 32, 1, 32, Some(color.as_ptr().cast()));
            let mask = CreateBitmap(32, 32, 1, 1, Some([0u8; 32 * 4].as_ptr().cast()));
            let icon = CreateIconIndirect(&ICONINFO {
                fIcon: false.into(),
                xHotspot: 3,
                yHotspot: 4,
                hbmMask: mask,
                hbmColor: color,
            });
            let _ = DeleteObject(color.into());
            let _ = DeleteObject(mask.into());
            icon.unwrap()
        };
        let copied = shape(HCURSOR(icon.0));
        unsafe { DestroyIcon(icon) }.unwrap();
        let red = [255, 0, 0, 128].repeat(32 * 32);
        assert_eq!(copied, custom(32, 32, (3, 4), red));
    }
}
