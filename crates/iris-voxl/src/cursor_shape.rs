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

/// How much two pictures of a cursor differ, from 0.0 to 1.0, relative to what they cover. `None`
/// if they can't be the same one. macOS doesn't draw its own cursors the same way every time.
#[cfg(any(target_os = "macos", test))]
fn difference(a: &CursorShape, b: &CursorShape) -> Option<f64> {
    let picture = |shape: &CursorShape| match shape {
        CursorShape::Custom {
            width,
            height,
            hotspot_x,
            hotspot_y,
            rgba,
            ..
        } => Some((
            [*width as i32, *height as i32, *hotspot_x, *hotspot_y],
            rgba.clone(),
        )),
        _ => None,
    };
    let ((a_size, a), (b_size, b)) = (picture(a)?, picture(b)?);
    if a_size.iter().zip(b_size).any(|(a, b)| a.abs_diff(b) > 1) {
        return None;
    }
    // Premultiplied, with the alpha. Nothing is outside the picture.
    let pixel = |[width, height, ..]: [i32; 4], rgba: &[u8], x: i32, y: i32| {
        if x >= width || y >= height {
            return [0; 4];
        }
        let at = (y * width + x) as usize * 4;
        let [r, g, b, a] = [0, 1, 2, 3].map(|i| i32::from(rgba[at + i]));
        [r * a / 255, g * a / 255, b * a / 255, a]
    };
    let (mut apart, mut covered) = (0, 0);
    for y in 0..a_size[1].max(b_size[1]) {
        for x in 0..a_size[0].max(b_size[0]) {
            let (a, b) = (pixel(a_size, &a, x, y), pixel(b_size, &b, x, y));
            let most = a.iter().zip(b).map(|(a, b)| (a - b).abs()).max();
            apart += i64::from(most.unwrap_or(0));
            covered += i64::from(a[3].max(b[3]));
        }
    }
    (covered > 0).then_some(apart as f64 / covered as f64)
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
    use super::{custom, difference, CursorShape, StandardCursor, ARROW};
    use crate::mac::desktop::render;
    use objc2::{msg_send, rc::Retained, ClassType};
    use objc2_app_kit::NSCursor;
    use parking_lot::Mutex;

    /// Two pictures that differ by less show the same cursor.
    // shortcut: an estimate, measure it on a Mac if cursors are mixed up or sent as pictures.
    const ALIKE: f64 = 0.25;

    /// What the system's own cursors look like.
    static STANDARDS: Mutex<Vec<(CursorShape, StandardCursor)>> = Mutex::new(Vec::new());

    /// Doesn't ask whether the cursor is visible: macOS hides it whenever somebody types, but the
    /// client's pointer has to stay. Game mode hides that one by itself.
    #[allow(deprecated)]
    pub fn sample() -> CursorShape {
        objc2::rc::autoreleasepool(|_| {
            let cursor = NSCursor::currentSystemCursor();
            let Some(shape) = cursor.and_then(|cursor| look(&cursor)) else {
                return ARROW;
            };
            let mut standards = STANDARDS.lock();
            let cursors = standard_cursors();
            // Again while some are missing, as AppKit may have them later.
            if standards.len() < cursors.len() {
                *standards = cursors
                    .into_iter()
                    .filter_map(|(cursor, standard)| Some((look(cursor.as_deref()?)?, standard)))
                    .collect();
            }
            let closest = standards
                .iter()
                .filter_map(|(look, cursor)| Some((difference(look, &shape)?, *cursor)))
                .min_by(|(a, _), (b, _)| a.total_cmp(b));
            match closest {
                Some((apart, cursor)) if apart < ALIKE => CursorShape::Standard { cursor },
                _ => shape,
            }
        })
    }

    /// One pixel for every point, whatever the display's scale is.
    pub(super) fn look(cursor: &NSCursor) -> Option<CursorShape> {
        let (width, height, rgba) = render(cursor, 1.0)?;
        let hotspot = cursor.hotSpot();
        let hotspot = (hotspot.x.round() as i32, hotspot.y.round() as i32);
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

    #[cfg(any(windows, target_os = "macos"))]
    #[test]
    fn cursors_drawn_a_little_differently_are_the_same() {
        // An upright or a flat bar, whose edge is as opaque as given.
        let bar = |upright: bool, hotspot, edge: u8| {
            let rgba = (0..16 * 16).flat_map(|i| {
                let across = if upright { i % 16 } else { i / 16 };
                let alpha = match across {
                    4 | 11 => edge,
                    5..=10 => 255,
                    _ => 0,
                };
                [0, 0, 0, alpha]
            });
            custom(16, 16, (hotspot, 8), rgba.collect())
        };
        let upright = bar(true, 8, 100);
        assert_eq!(difference(&upright, &upright), Some(0.0));
        assert!(difference(&upright, &bar(true, 9, 160)).unwrap() < 0.1);
        assert!(difference(&upright, &bar(false, 8, 100)).unwrap() > 0.5);
        assert_eq!(difference(&upright, &bar(true, 2, 100)), None);
        assert_eq!(difference(&upright, &CursorShape::Hidden), None);
    }

    /// As on a Retina display: 64 pixels a side for 32 points.
    #[cfg(target_os = "macos")]
    #[test]
    fn retina_cursors_are_sent_in_points() {
        use objc2::{msg_send, rc::Retained, AnyThread};
        use objc2_app_kit::{NSCursor, NSImage};
        use objc2_foundation::{NSData, NSPoint, NSSize};

        let mut file = Vec::new();
        let mut encoder = png::Encoder::new(&mut file, 64, 64);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        let mut writer = encoder.write_header().unwrap();
        writer
            .write_image_data(&[255, 0, 0, 255].repeat(64 * 64))
            .unwrap();
        writer.finish().unwrap();
        let image = NSImage::initWithData(NSImage::alloc(), &NSData::with_bytes(&file)).unwrap();
        image.setSize(NSSize::new(32.0, 32.0));
        let hotspot = NSPoint::new(5.0, 7.0);
        // SAFETY: returns a cursor or nil.
        let cursor: Option<Retained<NSCursor>> =
            unsafe { msg_send![NSCursor::alloc(), initWithImage: &*image, hotSpot: hotspot] };
        let shape = super::platform::look(&cursor.unwrap()).unwrap();
        let CursorShape::Custom {
            width,
            height,
            hotspot_x,
            hotspot_y,
            ..
        } = shape
        else {
            panic!("{shape:?}");
        };
        assert_eq!((width, height, hotspot_x, hotspot_y), (32, 32, 5, 7));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn typing_does_not_hide_the_cursor() {
        objc2_app_kit::NSCursor::setHiddenUntilMouseMoves(true);
        let shape = sample_cursor_shape();
        objc2_app_kit::NSCursor::setHiddenUntilMouseMoves(false);
        assert_ne!(shape, Some(CursorShape::Hidden));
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
