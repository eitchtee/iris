//! Captures one display at a time, and moves between displays without its user
//! having to start over.

use std::ops::Deref;
#[cfg(any(target_os = "windows", test))]
use std::sync::Arc;
use std::time::{Duration, Instant};

use bytes::Bytes;
use iris_proto::protocol::StreamQuality;
#[cfg(any(target_os = "windows", test))]
use parking_lot::Mutex;

/// How long [`ScreenCapturer::next_frame`] waits for the picture to change.
const WAIT: Duration = Duration::from_millis(8);
/// How many pictures a second a [`ScreenCapturer`] makes until it is told otherwise.
const FIRST_FPS: u32 = 60;

/// The pixels of a picture. Their memory goes back to the capturer after the last clone, because
/// allocating megabytes for every frame takes longer than copying them.
#[derive(Debug, Clone)]
pub struct Pixels(Bytes);

impl Deref for Pixels {
    type Target = [u8];

    fn deref(&self) -> &[u8] {
        &self.0
    }
}

impl From<Pixels> for Bytes {
    fn from(pixels: Pixels) -> Self {
        pixels.0
    }
}

/// Buffers that no picture uses now.
#[cfg(any(target_os = "windows", test))]
#[derive(Default, Clone)]
struct Pool(Arc<Mutex<Vec<Vec<u8>>>>);

#[cfg(any(target_os = "windows", test))]
impl Pool {
    /// As many as a stream has in use at once.
    const KEEP: usize = 4;

    /// Pixels that `fill` writes. It gets `len` bytes left over from any earlier picture.
    fn pixels(&self, len: usize, fill: impl FnOnce(&mut [u8])) -> Pixels {
        let mut bytes = self.0.lock().pop().unwrap_or_default();
        bytes.resize(len, 0);
        fill(&mut bytes);
        Pixels(Bytes::from_owner(Pooled {
            bytes,
            pool: self.clone(),
        }))
    }
}

#[cfg(any(target_os = "windows", test))]
struct Pooled {
    bytes: Vec<u8>,
    pool: Pool,
}

#[cfg(any(target_os = "windows", test))]
impl AsRef<[u8]> for Pooled {
    fn as_ref(&self) -> &[u8] {
        &self.bytes
    }
}

#[cfg(any(target_os = "windows", test))]
impl Drop for Pooled {
    fn drop(&mut self) {
        let mut pool = self.pool.0.lock();
        if pool.len() < Pool::KEEP {
            pool.push(std::mem::take(&mut self.bytes));
        }
    }
}

/// Where a picture is.
#[derive(Debug, Clone)]
pub enum Image {
    /// In main memory. The alpha bytes have no meaning.
    Bgra {
        pixels: Pixels,
        /// Bytes from one row to the next.
        stride: usize,
    },
    /// Still on the GPU, for an encoder there.
    #[cfg(windows)]
    Gpu(crate::win::gpu::GpuPicture),
    /// The same on macOS.
    #[cfg(target_os = "macos")]
    PixelBuffer(crate::mac::stream::PixelBuffer),
}

/// A picture of a display. Both sides are even.
#[derive(Debug, Clone)]
pub struct CapturedFrame {
    pub width: u32,
    pub height: u32,
    pub image: Image,
    /// Since the capturer was created.
    pub timestamp_us: u64,
}

#[derive(Clone)]
struct Picture {
    width: usize,
    height: usize,
    image: Image,
}

/// Must stay on the thread that created it.
pub struct ScreenCapturer {
    /// `None` after a failed switch.
    source: Option<platform::Source>,
    display_id: String,
    quality: StreamQuality,
    show_cursor: bool,
    target_fps: u32,
    started: Instant,
}

impl ScreenCapturer {
    /// `display_id` is one that [`list_displays`](crate::displays::list_displays) returned.
    pub fn new(display_id: &str) -> Result<Self, String> {
        let quality = StreamQuality::default();
        Ok(Self {
            source: Some(platform::Source::open(display_id, quality)?),
            display_id: display_id.into(),
            quality,
            show_cursor: false,
            target_fps: FIRST_FPS,
            started: Instant::now(),
        })
    }

    /// Captures another display from now on, or the same one with its new settings. The next
    /// frame shows all of it, even if nothing on it changes.
    pub fn switch_display(&mut self, display_id: &str) -> Result<(), String> {
        // First, because Windows doesn't let one process capture a display twice.
        self.source = None;
        self.display_id = display_id.into();
        let source = platform::Source::open(display_id, self.quality)?;
        let source = self.source.insert(source);
        if self.show_cursor {
            source.set_show_cursor(true);
        }
        if self.target_fps != FIRST_FPS {
            source.set_target_fps(self.target_fps);
        }
        Ok(())
    }

    /// How much of the resolution pictures keep, on this display and later ones. After a change, the
    /// next frame shows all of the display, even if nothing on it changes.
    pub fn set_quality(&mut self, quality: StreamQuality) -> Result<(), String> {
        if std::mem::replace(&mut self.quality, quality) == quality {
            return Ok(());
        }
        // Capturing goes on from scratch, because a still display may send nothing after a mere
        // change of size.
        let display_id = self.display_id.clone();
        self.switch_display(&display_id)
    }

    /// Whether pictures include the machine's own cursor, on this display and later ones. They
    /// don't at first.
    pub fn set_show_cursor(&mut self, show: bool) {
        if std::mem::replace(&mut self.show_cursor, show) == show {
            return;
        }
        if let Some(source) = &mut self.source {
            source.set_show_cursor(show);
        }
    }

    /// How many pictures a second to make at most, on this display and later ones. At first it is
    /// 60. Windows makes one whenever the display changes, whatever this is.
    pub fn set_target_fps(&mut self, fps: u32) {
        if std::mem::replace(&mut self.target_fps, fps) == fps {
            return;
        }
        if let Some(source) = &mut self.source {
            source.set_target_fps(fps);
        }
    }

    /// The display as it is now. `None` if it didn't change for a moment.
    pub fn next_frame(&mut self) -> Result<Option<CapturedFrame>, String> {
        #[cfg(target_os = "macos")]
        if self.source.as_ref().is_some_and(|s| s.is_outdated()) {
            let display_id = self.display_id.clone();
            self.switch_display(&display_id)?;
        }
        let source = self.source.as_mut().ok_or("no display is being captured")?;
        let picture = source.next()?;
        Ok(picture.map(|p| CapturedFrame {
            // An odd last row or column is left out.
            width: p.width as u32 & !1,
            height: p.height as u32 & !1,
            image: p.image,
            timestamp_us: self.started.elapsed().as_micros() as u64,
        }))
    }
}

#[cfg(target_os = "windows")]
pub(crate) use platform::measure;

/// The size to capture a `width`x`height` display at, so that H.264 can hold it: up to 4096
/// pixels a side and as many in total as 4096x2304.
#[cfg(any(target_os = "windows", test))]
fn fit(width: usize, height: usize) -> (usize, usize) {
    fit_within(width, height, MOST_PIXELS)
}

/// What H.264 can hold.
#[cfg(any(target_os = "windows", target_os = "macos", test))]
const MOST_PIXELS: f64 = 4096.0 * 2304.0;

/// The size for pictures of a `width`x`height` display that a Windows GPU scales.
#[cfg(any(target_os = "windows", test))]
fn fit_windows(width: usize, height: usize, quality: StreamQuality) -> (usize, usize) {
    let pixels = match quality {
        StreamQuality::Balanced => 2560.0 * 1440.0,
        StreamQuality::Sharp => 3200.0 * 1800.0,
        StreamQuality::Native => MOST_PIXELS,
    };
    fit_within(width, height, pixels)
}

/// The size to capture a macOS display of `width`x`height` points at, which has `density` pixels
/// for each point on a side. Apple's encoders need 20 to 50 ms for all the pixels of a big Retina
/// display, so only `Native` takes them. `Sharp` takes those of a 14-inch MacBook Pro, and scales
/// bigger displays down as little as it can, because that blurs text. Both sides are even.
#[cfg(any(target_os = "macos", test))]
fn fit_mac(width: f64, height: f64, density: f64, quality: StreamQuality) -> (usize, usize) {
    let (scale, pixels) = match quality {
        StreamQuality::Balanced => (1.0, 2560.0 * 1600.0),
        StreamQuality::Sharp => (density, 3200.0 * 2000.0),
        StreamQuality::Native => (density, MOST_PIXELS),
    };
    let even = |side: f64| (side * scale).round() as usize & !1;
    fit_within(even(width), even(height), pixels)
}

/// Up to 4096 pixels a side and `pixels` in total.
#[cfg(any(target_os = "windows", target_os = "macos", test))]
fn fit_within(width: usize, height: usize, pixels: f64) -> (usize, usize) {
    let (w, h) = (width as f64, height as f64);
    let scale = (4096.0 / w.max(h)).min((pixels / (w * h)).sqrt());
    if scale >= 1.0 {
        return (width, height);
    }
    ((w * scale) as usize & !1, (h * scale) as usize & !1)
}

/// Which of the `len` rows or columns of a cursor that starts at `at` are inside a picture with
/// `side` of them.
#[cfg(any(target_os = "windows", test))]
pub(crate) fn inside(at: i32, len: i32, side: i32) -> std::ops::Range<i32> {
    (-at).clamp(0, len)..(side - at).clamp(0, len)
}

/// Copies BGRA rows of `pitch` bytes to `out`, without padding and turned clockwise by `turns`
/// quarters. `out` holds rows of `width` pixels, which are columns of `from` after an odd turn.
#[cfg(any(target_os = "windows", test))]
fn copy_turned(from: &[u8], pitch: usize, turns: usize, width: usize, out: &mut [u8]) {
    let row = width * 4;
    if turns == 0 && pitch == row {
        return out.copy_from_slice(&from[..out.len()]);
    }
    if turns == 0 {
        for (to, from) in out.chunks_exact_mut(row).zip(from.chunks(pitch)) {
            to.copy_from_slice(&from[..row]);
        }
        return;
    }
    // Where the first pixel comes from, and how far from there the next one in its row and the
    // one below it are.
    let height = out.len() / row;
    let (first, right, down) = match turns {
        1 => ((width - 1) * pitch, -(pitch as isize), 4),
        2 => (
            (height - 1) * pitch + (width - 1) * 4,
            -4,
            -(pitch as isize),
        ),
        _ => ((height - 1) * 4, pitch as isize, -4),
    };
    // Squares that fit in the cache, because whole rows of one side are columns of the other.
    const SQUARE: usize = 32;
    for (band, rows) in out.chunks_mut(SQUARE * row).enumerate() {
        for left in (0..row).step_by(SQUARE * 4) {
            for (y, line) in rows.chunks_exact_mut(row).enumerate() {
                let y = (band * SQUARE + y) as isize;
                let mut at = first as isize + y * down + (left / 4) as isize * right;
                let end = row.min(left + SQUARE * 4);
                for pixel in line[left..end].chunks_exact_mut(4) {
                    pixel.copy_from_slice(&from[at as usize..][..4]);
                    at += right;
                }
            }
        }
    }
}

/// Desktop Duplication, whose pictures stay on the GPU if it has an encoder, and GDI where that isn't available: over Remote Desktop, while another
/// program has the display, and for displays too big for H.264.
#[cfg(target_os = "windows")]
mod platform {
    use std::time::{Duration, Instant};

    use iris_proto::protocol::{DisplayInfo, StreamQuality};
    use windows::Win32::Foundation::E_UNEXPECTED;
    use windows::Win32::Graphics::Direct3D11::{
        ID3D11Texture2D, D3D11_MAPPED_SUBRESOURCE, D3D11_MAP_READ, D3D11_TEXTURE2D_DESC,
    };
    use windows::Win32::Graphics::Dxgi::{
        IDXGIOutputDuplication, IDXGIResource, DXGI_ERROR_WAIT_TIMEOUT, DXGI_OUTDUPL_FRAME_INFO,
    };
    use windows::Win32::Graphics::Gdi::{
        CreateCompatibleDC, CreateDIBSection, DeleteDC, DeleteObject, GdiFlush, GetDC, GetObjectW,
        ReleaseDC, SelectObject, SetBrushOrgEx, SetStretchBltMode, StretchBlt, BITMAP, BITMAPINFO,
        BITMAPINFOHEADER, BI_RGB, COLORONCOLOR, DIB_RGB_COLORS, HALFTONE, HBITMAP, HDC, HGDIOBJ,
        SRCCOPY,
    };
    use windows::Win32::Media::{timeBeginPeriod, timeEndPeriod};
    use windows::Win32::UI::WindowsAndMessaging::{
        DrawIconEx, GetCursorInfo, GetIconInfo, CURSORINFO, CURSOR_SHOWING, DI_NORMAL, HCURSOR,
        HICON, ICONINFO,
    };

    use super::{copy_turned, fit, fit_windows, inside, Image, Picture, Pixels, Pool, WAIT};
    use crate::displays::{list_displays, PhysicalPixels};
    use crate::hw_encoder::encodes_on;
    use crate::win::capture::{duplicate, open_dup, Dup};
    use crate::win::gpu::{prioritize, Gpu, Screen};
    use crate::win::{cast, follow_input_desktop, from_wide, outputs, Output};
    use crate::win_desktop::{self, is_running_as_system};

    /// GDI doesn't say when the picture changes, so it is compared at this interval.
    const GDI_INTERVAL: Duration = Duration::from_millis(16);
    /// How often to look for an image of Desktop Duplication that shares its device.
    const POLL: Duration = Duration::from_micros(500);
    /// How often Desktop Duplication is tried again while GDI stands in for it.
    const RETRY: Duration = Duration::from_secs(3);

    /// Has waits end within a millisecond of their time, instead of up to 16 late.
    struct FineTimer;

    impl FineTimer {
        fn start() -> Self {
            unsafe { timeBeginPeriod(1) };
            Self
        }
    }

    impl Drop for FineTimer {
        fn drop(&mut self) {
            unsafe { timeEndPeriod(1) };
        }
    }

    /// Desktop Duplication, and where its images go.
    enum Duplication {
        Gpu(IDXGIOutputDuplication, Screen),
        /// `usize` is how many quarters clockwise the display is turned from what `Dup` sees.
        Memory(Dup, usize),
    }

    impl Duplication {
        /// Width and height as the display shows them.
        fn size(&self) -> (usize, usize) {
            match self {
                Self::Gpu(_, screen) => screen.size(),
                Self::Memory(dup, turns) => size(dup, *turns),
            }
        }
    }

    pub struct Source {
        display: DisplayInfo,
        /// Only for pictures on the GPU. Scaling in main memory would take longer than encoding all
        /// the pixels.
        quality: StreamQuality,
        dup: Option<Duplication>,
        /// The GPU has no encoder, or failed.
        in_memory: bool,
        /// `dup` has just been opened.
        first: bool,
        retry_at: Instant,
        /// What GDI last saw, and when.
        last: Option<Pixels>,
        looked: Instant,
        pool: Pool,
        show_cursor: bool,
        /// The last picture, without a cursor. `None` if it is on the GPU.
        clean: Option<Picture>,
        /// The cursor that was drawn on it.
        drawn: Option<Cursor>,
        scratch: Option<Scratch>,
        _timer: FineTimer,
    }

    /// Where the cursor is on the desktop, and its shape.
    #[derive(Debug, Clone, Copy, PartialEq)]
    struct Cursor {
        shape: HCURSOR,
        x: i32,
        y: i32,
    }

    impl Cursor {
        /// `None` while it is hidden or on another display.
        fn on(display: &DisplayInfo) -> Option<Self> {
            let _dpi = PhysicalPixels::enter();
            let mut info = CURSORINFO {
                cbSize: size_of::<CURSORINFO>() as u32,
                ..Default::default()
            };
            // Fails while a desktop shows that this process may not see.
            unsafe { GetCursorInfo(&mut info) }.ok()?;
            let (x, y) = (info.ptScreenPos.x, info.ptScreenPos.y);
            let here = (display.x..display.x + display.width as i32).contains(&x)
                && (display.y..display.y + display.height as i32).contains(&y);
            let shown = info.flags.0 & CURSOR_SHOWING.0 != 0 && !info.hCursor.is_invalid();
            (here && shown).then_some(Self {
                shape: info.hCursor,
                x,
                y,
            })
        }
    }

    /// A small bitmap that GDI can draw on.
    struct Scratch {
        dc: HDC,
        bitmap: HBITMAP,
        old: HGDIOBJ,
        bits: *mut u8,
        width: i32,
        height: i32,
    }

    impl Scratch {
        fn new(width: i32, height: i32) -> windows::core::Result<Self> {
            let mut bits = std::ptr::null_mut();
            unsafe {
                let info = bitmap_info(width, height);
                let bitmap = CreateDIBSection(None, &info, DIB_RGB_COLORS, &mut bits, None, 0)?;
                let dc = CreateCompatibleDC(None);
                Ok(Self {
                    dc,
                    bitmap,
                    old: SelectObject(dc, bitmap.into()),
                    bits: bits.cast(),
                    width,
                    height,
                })
            }
        }

        fn pixels(&mut self) -> &mut [u8] {
            let len = (self.width * self.height * 4) as usize;
            // SAFETY: the bitmap has this size and lives as long as this.
            unsafe {
                let _ = GdiFlush();
                std::slice::from_raw_parts_mut(self.bits, len)
            }
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            unsafe {
                SelectObject(self.dc, self.old);
                let _ = DeleteObject(self.bitmap.into());
                let _ = DeleteDC(self.dc);
            }
        }
    }

    fn bitmap_info(width: i32, height: i32) -> BITMAPINFO {
        BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: width,
                // Top row first.
                biHeight: -height,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        }
    }

    /// The size of a cursor and its hotspot.
    pub(crate) fn measure(shape: HCURSOR) -> windows::core::Result<((i32, i32), (i32, i32))> {
        let mut icon = ICONINFO::default();
        let mut mask = BITMAP::default();
        unsafe {
            GetIconInfo(HICON(shape.0), &mut icon)?;
            let size = size_of::<BITMAP>() as i32;
            let got = GetObjectW(icon.hbmMask.into(), size, Some((&raw mut mask).cast()));
            let _ = DeleteObject(icon.hbmMask.into());
            if icon.hbmColor.is_invalid() {
                // Without colours, the mask has a second image below the first.
                mask.bmHeight /= 2;
            } else {
                let _ = DeleteObject(icon.hbmColor.into());
            }
            if got == 0 || mask.bmWidth <= 0 || mask.bmHeight <= 0 {
                return Err(E_UNEXPECTED.into());
            }
        }
        let hotspot = (icon.xHotspot as i32, icon.yHotspot as i32);
        Ok(((mask.bmWidth, mask.bmHeight), hotspot))
    }

    /// Draws a cursor whose hotspot is at `at` on BGRA rows of `width` pixels, which show the
    /// display at `scale`. GDI draws on a copy of what is below the cursor, so shapes that invert
    /// the screen, such as the text cursor, look as they do on the machine itself.
    fn draw_cursor(
        shape: HCURSOR,
        at: (i32, i32),
        scale: f64,
        out: &mut [u8],
        width: usize,
        scratch: &mut Option<Scratch>,
    ) -> windows::core::Result<()> {
        let (size, hotspot) = measure(shape)?;
        let scaled = |n: i32| (n as f64 * scale).round() as i32;
        let (w, h) = (scaled(size.0).max(1), scaled(size.1).max(1));
        let (left, top) = (scaled(at.0 - hotspot.0), scaled(at.1 - hotspot.1));

        let scratch = match scratch {
            Some(s) if (s.width, s.height) == (w, h) => s,
            stale => stale.insert(Scratch::new(w, h)?),
        };
        let columns = inside(left, w, width as i32);
        let rows = inside(top, h, (out.len() / (width * 4)) as i32);
        if columns.is_empty() || rows.is_empty() {
            return Ok(());
        }
        let len = columns.len() * 4;
        // Where each row starts in the scratch bitmap and in the picture.
        let starts = rows.map(|y| {
            let from = (y * w + columns.start) as usize * 4;
            let to = (top + y) as usize * width + (left + columns.start) as usize;
            (from, to * 4)
        });
        let pixels = scratch.pixels();
        for (small, big) in starts.clone() {
            pixels[small..][..len].copy_from_slice(&out[big..][..len]);
        }
        unsafe { DrawIconEx(scratch.dc, 0, 0, HICON(shape.0), w, h, 0, None, DI_NORMAL)? };
        let pixels = scratch.pixels();
        for (small, big) in starts {
            out[big..][..len].copy_from_slice(&pixels[small..][..len]);
        }
        Ok(())
    }

    impl Source {
        pub fn open(display_id: &str, quality: StreamQuality) -> Result<Self, String> {
            let mut displays = list_displays()?.into_iter();
            let display = displays
                .find(|d| d.id == display_id)
                .ok_or_else(|| format!("no display {display_id}"))?;
            let mut source = Self {
                display,
                quality,
                dup: None,
                in_memory: false,
                first: true,
                retry_at: Instant::now(),
                last: None,
                looked: Instant::now(),
                pool: Pool::default(),
                show_cursor: false,
                clean: None,
                drawn: None,
                scratch: None,
                _timer: FineTimer::start(),
            };
            if let Err(e) = source.duplicate() {
                log::info!("capturing {display_id} with GDI: {e}");
            }
            Ok(source)
        }

        fn duplicate(&mut self) -> Result<(), String> {
            self.retry_at = Instant::now() + RETRY;
            follow_input_desktop();
            let output = outputs()
                .into_iter()
                .find(|o| from_wide(&o.desc.DeviceName) == self.display.id)
                .ok_or("DXGI doesn't have it")?;
            let size = (self.display.width as usize, self.display.height as usize);
            if fit(size.0, size.1) != size {
                return Err("it has to be scaled down".into());
            }
            // Counts from 1, and 0 means unspecified.
            let turns = output.desc.Rotation.0.saturating_sub(1) as usize;
            let on_gpu = if self.in_memory {
                Err("not on the GPU".into())
            } else {
                duplicate_on_gpu(&output, turns, self.quality)
            };
            let (dup, place) = match on_gpu {
                Ok(dup) => (dup, "on the GPU"),
                Err(e) => {
                    log::debug!("{} goes through main memory: {e}", self.display.id);
                    (duplicate_to_memory(&output, turns)?, "in main memory")
                }
            };
            let (width, height) = match &dup {
                Duplication::Gpu(_, screen) => screen.picture_size(),
                Duplication::Memory(..) => (self.display.width, self.display.height),
            };
            log::info!(
                "capturing {} ({}x{}) at {width}x{height} with Desktop Duplication, {place}",
                self.display.id,
                self.display.width,
                self.display.height
            );
            self.dup = Some(dup);
            self.first = true;
            Ok(())
        }

        pub fn set_show_cursor(&mut self, show: bool) {
            self.show_cursor = show;
        }

        pub fn set_target_fps(&mut self, _: u32) {}

        /// The next picture, which is the last one again if only the cursor changed.
        pub fn next(&mut self) -> Result<Option<Picture>, String> {
            let fresh = self.next_clean()?;
            let cursor = self
                .show_cursor
                .then(|| Cursor::on(&self.display))
                .flatten();
            if !fresh && cursor == self.drawn {
                return Ok(None);
            }
            self.drawn = cursor;
            let cursor = cursor.map(|c| (c.shape, (c.x - self.display.x, c.y - self.display.y)));
            let Some(clean) = &self.clean else {
                let Some(Duplication::Gpu(_, screen)) = &mut self.dup else {
                    return Ok(None);
                };
                return match screen.picture(cursor) {
                    Ok(picture) => Ok(picture.map(|picture| Picture {
                        width: picture.size().0 as usize,
                        height: picture.size().1 as usize,
                        image: Image::Gpu(picture),
                    })),
                    Err(e) => {
                        self.leave_gpu(&e);
                        Ok(None)
                    }
                };
            };
            let (Some((shape, at)), Image::Bgra { pixels, stride }) = (cursor, &clean.image) else {
                return Ok(Some(clean.clone()));
            };
            let scale = clean.width as f64 / self.display.width as f64;
            let scratch = &mut self.scratch;
            let pixels = self.pool.pixels(pixels.len(), |out| {
                out.copy_from_slice(pixels);
                // Programs may destroy their cursor at any time.
                if let Err(e) = draw_cursor(shape, at, scale, out, clean.width, scratch) {
                    log::debug!("cannot draw the cursor: {e}");
                }
            });
            Ok(Some(Picture {
                image: Image::Bgra {
                    pixels,
                    stride: *stride,
                },
                ..*clean
            }))
        }

        /// Captures through main memory from now on, unless a new device may do better.
        fn leave_gpu(&mut self, why: &str) {
            log::warn!("cannot make pictures on the GPU: {why}");
            self.in_memory =
                !matches!(&self.dup, Some(Duplication::Gpu(_, screen)) if screen.is_lost());
            self.dup = None;
            self.retry_at = Instant::now();
        }

        /// Waits for a new picture without the cursor, which goes to `clean` or stays on the GPU.
        /// Returns early with `false` when the mouse moves.
        fn next_clean(&mut self) -> Result<bool, String> {
            // Without this, GDI would keep showing the desktop it started on.
            if is_running_as_system() && win_desktop::follow_input_desktop() == Ok(true) {
                log::info!("the input desktop changed");
                self.dup = None;
                self.last = None;
                self.retry_at = Instant::now();
            }
            if self.dup.is_none() && Instant::now() >= self.retry_at {
                if let Err(e) = self.duplicate() {
                    log::debug!("still capturing {} with GDI: {e}", self.display.id);
                }
            }
            let Some(dup) = &mut self.dup else {
                let picture = self.next_gdi()?;
                let fresh = picture.is_some();
                self.clean = picture.or(self.clean.take());
                return Ok(fresh);
            };
            // Duplication only has what is drawn after it starts, and black until then.
            if std::mem::take(&mut self.first) {
                let whole = screenshot(&self.display, &self.pool)
                    .filter(|p| (p.width, p.height) == dup.size());
                if let Some(whole) = whole {
                    self.clean = match (dup, &whole.image) {
                        (Duplication::Gpu(_, screen), Image::Bgra { pixels, .. }) => {
                            screen.upload(pixels);
                            None
                        }
                        _ => Some(whole),
                    };
                    return Ok(true);
                }
            }
            let taken = match dup {
                Duplication::Gpu(dup, screen) => {
                    match acquire(dup, true, |image| Ok(screen.load(image))) {
                        Ok(Some(Err(e))) => {
                            self.leave_gpu(&e);
                            return Ok(false);
                        }
                        taken => taken.map(|taken| taken.map(|_| None)),
                    }
                }
                Duplication::Memory(dup, turns) => acquire(&dup.dup, false, |image| {
                    copy(dup, *turns, &self.pool, image)
                })
                .map(|taken| taken.map(Some)),
            };
            match taken {
                Ok(Some(clean)) => {
                    self.clean = clean;
                    Ok(true)
                }
                Ok(None) => Ok(false),
                // A desktop switch, a UAC prompt or a new display mode.
                Err(e) => {
                    log::info!("Desktop Duplication was interrupted: {e}");
                    self.dup = None;
                    self.last = None;
                    self.retry_at = Instant::now();
                    Ok(false)
                }
            }
        }

        fn next_gdi(&mut self) -> Result<Option<Picture>, String> {
            std::thread::sleep(GDI_INTERVAL.saturating_sub(self.looked.elapsed()));
            self.looked = Instant::now();
            match screenshot(&self.display, &self.pool) {
                Some(picture) => {
                    let Image::Bgra { pixels, .. } = &picture.image else {
                        return Ok(None);
                    };
                    if self.last.as_deref() == Some(&**pixels) {
                        return Ok(None);
                    }
                    self.last = Some(pixels.clone());
                    Ok(Some(picture))
                }
                None if list_displays()?.iter().any(|d| d.id == self.display.id) => {
                    // The secure desktop is showing, which only the system may look at.
                    Ok(None)
                }
                None => Err(format!("{} is gone", self.display.id)),
            }
        }
    }

    fn duplicate_on_gpu(
        output: &Output,
        turns: usize,
        quality: StreamQuality,
    ) -> Result<Duplication, String> {
        let gpu = Gpu::on(&output.adapter)?;
        // Others would have to read every picture back.
        if !encodes_on(gpu.luid) {
            return Err("its GPU has no encoder".into());
        }
        let (dup, width, height) = duplicate(output, &gpu.device)?;
        let (w, h) = fit_windows(width as usize, height as usize, quality);
        // Images come unturned, while this is the size of the desktop.
        let size = if turns % 2 == 0 {
            (width, height)
        } else {
            (height, width)
        };
        Ok(Duplication::Gpu(
            dup,
            Screen::new(gpu, size, turns, (w as u32, h as u32))?,
        ))
    }

    fn duplicate_to_memory(output: &Output, turns: usize) -> Result<Duplication, String> {
        let mut dup = open_dup(output)?;
        if turns % 2 == 1 {
            unturn(&mut dup).map_err(|e| format!("a staging texture: {e}"))?;
        }
        // Or the copy of each image waits until a game has drawn its frame.
        match unsafe { dup.ctx.GetDevice() } {
            Ok(device) => prioritize(&device),
            Err(e) => log::warn!("capturing gets no GPU priority: {e}"),
        }
        Ok(Duplication::Memory(dup, turns))
    }

    /// Makes room for the images of a display on its side. They come unturned, while `open_dup`
    /// goes by the size of the desktop.
    fn unturn(d: &mut Dup) -> windows::core::Result<()> {
        std::mem::swap(&mut d.width, &mut d.height);
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        let mut staging = None;
        unsafe {
            d.staging.GetDesc(&mut desc);
            (desc.Width, desc.Height) = (d.width, d.height);
            let device = d.ctx.GetDevice()?;
            device.CreateTexture2D(&desc, None, Some(&mut staging))?;
        }
        d.staging = staging.ok_or(E_UNEXPECTED)?;
        Ok(())
    }

    /// Width and height as the display shows them.
    fn size(d: &Dup, turns: usize) -> (usize, usize) {
        let (width, height) = (d.width as usize, d.height as usize);
        if turns % 2 == 0 {
            (width, height)
        } else {
            (height, width)
        }
    }

    /// Has `take` copy the next image, and gives it back at once. `None` if there is no new one.
    ///
    /// `AcquireNextFrame` locks its device for as long as it waits, which would keep an encoder
    /// that shares the device from its work, so with `shared` it doesn't wait.
    fn acquire<T>(
        dup: &IDXGIOutputDuplication,
        shared: bool,
        take: impl FnOnce(&ID3D11Texture2D) -> Result<T, String>,
    ) -> Result<Option<T>, String> {
        let mut info = DXGI_OUTDUPL_FRAME_INFO::default();
        let mut image: Option<IDXGIResource> = None;
        let wait = if shared { Duration::ZERO } else { WAIT };
        let until = Instant::now() + WAIT;
        unsafe {
            loop {
                match dup.AcquireNextFrame(wait.as_millis() as u32, &mut info, &mut image) {
                    Ok(()) => break,
                    Err(e) if e.code() != DXGI_ERROR_WAIT_TIMEOUT => return Err(e.to_string()),
                    Err(_) if Instant::now() >= until => return Ok(None),
                    Err(_) if shared => std::thread::sleep(POLL),
                    Err(_) => {}
                }
            }
            let taken = match &image {
                // Without a present time, there is no new image: only the pointer moved.
                Some(image) if info.LastPresentTime != 0 => {
                    cast(image).and_then(|texture| take(&texture)).map(Some)
                }
                _ => Ok(None),
            };
            drop(image);
            dup.ReleaseFrame().map_err(|e| e.to_string())?;
            taken
        }
    }

    fn copy(
        d: &Dup,
        turns: usize,
        pool: &Pool,
        image: &ID3D11Texture2D,
    ) -> Result<Picture, String> {
        let (row, rows) = (d.width as usize * 4, d.height as usize);
        let (width, height) = size(d, turns);
        let mut map = D3D11_MAPPED_SUBRESOURCE::default();
        unsafe {
            d.ctx.CopyResource(&d.staging, image);
            d.ctx
                .Map(&d.staging, 0, D3D11_MAP_READ, 0, Some(&mut map))
                .map_err(|e| format!("Map: {e}"))?;
            let pitch = map.RowPitch as usize;
            // SAFETY: while mapped, there are `rows` rows of `pitch` bytes, the last of which may
            // end without its padding.
            let mapped =
                std::slice::from_raw_parts(map.pData as *const u8, pitch * (rows - 1) + row);
            let pixels = pool.pixels(row * rows, |out| {
                copy_turned(mapped, pitch, turns, width, out)
            });
            d.ctx.Unmap(&d.staging, 0);
            Ok(Picture {
                width,
                height,
                image: Image::Bgra {
                    pixels,
                    stride: width * 4,
                },
            })
        }
    }

    /// `None` when this process may not see the current desktop.
    fn screenshot(display: &DisplayInfo, pool: &Pool) -> Option<Picture> {
        let _dpi = PhysicalPixels::enter();
        let (from_w, from_h) = (display.width as usize, display.height as usize);
        let (width, height) = fit(from_w, from_h);
        let info = bitmap_info(width as i32, height as i32);
        let mut bits = std::ptr::null_mut();
        unsafe {
            let screen = GetDC(None);
            let memory = CreateCompatibleDC(Some(screen));
            let bitmap = CreateDIBSection(None, &info, DIB_RGB_COLORS, &mut bits, None, 0);
            let picture = bitmap.ok().and_then(|bitmap| {
                let old = SelectObject(memory, bitmap.into());
                // Looks best but is slow, even when there is nothing to scale.
                let scaled = (width, height) != (from_w, from_h);
                SetStretchBltMode(memory, if scaled { HALFTONE } else { COLORONCOLOR });
                let _ = SetBrushOrgEx(memory, 0, 0, None);
                let copied = StretchBlt(
                    memory,
                    0,
                    0,
                    width as i32,
                    height as i32,
                    Some(screen),
                    display.x,
                    display.y,
                    from_w as i32,
                    from_h as i32,
                    SRCCOPY,
                )
                .as_bool();
                let _ = GdiFlush();
                let len = width * height * 4;
                let bgra = copied.then(|| {
                    // SAFETY: the bitmap has this size and is deleted only below.
                    let shot = std::slice::from_raw_parts(bits.cast::<u8>(), len);
                    pool.pixels(len, |out| out.copy_from_slice(shot))
                });
                SelectObject(memory, old);
                let _ = DeleteObject(bitmap.into());
                bgra
            });
            let _ = DeleteDC(memory);
            ReleaseDC(None, screen);
            picture.map(|pixels| Picture {
                width,
                height,
                image: Image::Bgra {
                    pixels,
                    stride: width * 4,
                },
            })
        }
    }

    #[cfg(test)]
    mod tests {
        use std::collections::VecDeque;
        use std::ffi::CString;
        use std::sync::atomic::{AtomicBool, Ordering::Relaxed};

        use windows::core::{w, PCSTR};
        use windows::Win32::Foundation::HMODULE;
        use windows::Win32::Graphics::Direct3D::Fxc::D3DCompile;
        use windows::Win32::Graphics::Direct3D::{
            D3D11_PRIMITIVE_TOPOLOGY_TRIANGLELIST, D3D_DRIVER_TYPE_UNKNOWN,
        };
        use windows::Win32::Graphics::Direct3D11::*;
        use windows::Win32::Graphics::Dxgi::Common::{
            DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC,
        };
        use windows::Win32::Graphics::Gdi::{PatBlt, BLACKNESS, WHITENESS};
        use windows::Win32::UI::WindowsAndMessaging::{
            CreateWindowExW, DestroyWindow, LoadCursorW, IDC_ARROW, IDC_IBEAM, WS_EX_NOACTIVATE,
            WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_POPUP, WS_VISIBLE,
        };

        use iris_proto::protocol::VideoCodec;

        use super::*;
        use crate::encoder_trait::{EncoderConfig, Frame, FrameFormat, Plane, VideoEncoder};
        use crate::hw_encoder::{bgra_to_nv12, MediaFoundationEncoder};

        #[test]
        fn cursors_are_drawn_around_their_hotspot_and_clipped() {
            const SIDE: usize = 200;
            let arrow = unsafe { LoadCursorW(None, IDC_ARROW) }.unwrap();
            let beam = unsafe { LoadCursorW(None, IDC_IBEAM) }.unwrap();
            let mut scratch = None;
            // The bounds of what changed on a grey level: left, top, right, bottom.
            let mut draw = |shape, at, scale, grey: u8| {
                let mut out = vec![grey; SIDE * SIDE * 4];
                draw_cursor(shape, at, scale, &mut out, SIDE, &mut scratch).unwrap();
                let changed = out
                    .chunks(4)
                    .enumerate()
                    .filter(|(_, p)| p[..3].iter().any(|c| c.abs_diff(grey) > 64))
                    .map(|(i, _)| ((i % SIDE) as i32, (i / SIDE) as i32));
                changed.fold(None, |b, (x, y)| {
                    let (l, t, r, b) = b.unwrap_or((x, y, x, y));
                    Some((l.min(x), t.min(y), r.max(x), b.max(y)))
                })
            };
            let near = |a: i32, b: i32| (a - b).abs() <= 3;

            // The tip of the arrow is its hotspot.
            let whole = draw(arrow, (60, 70), 1.0, 128).unwrap();
            assert!(near(whole.0, 60) && near(whole.1, 70), "{whole:?}");
            // Text cursors invert the screen and are around their hotspot.
            for grey in [0, 255] {
                let seen = draw(beam, (100, 100), 1.0, grey).expect("a visible text cursor");
                assert!(seen.0 <= 100 && seen.2 >= 100, "{seen:?}");
                assert!(seen.1 < 100 && seen.3 > 100, "{seen:?}");
            }
            // At half the size, everything is half as far from the origin.
            let half = draw(arrow, (60, 70), 0.5, 128).unwrap();
            assert!(near(half.0, 30) && near(half.1, 35), "{half:?}");
            assert!(near(half.3 - half.1, (whole.3 - whole.1) / 2), "{half:?}");
            // Only what is on the picture shows, also at its last pixel.
            let edge = SIDE as i32 - 1;
            let corner = draw(arrow, (edge - 4, edge - 4), 1.0, 128).unwrap();
            assert!(near(corner.0, edge - 4) && corner.3 == edge, "{corner:?}");
            draw(arrow, (edge, edge), 1.0, 128);
            draw(beam, (0, 0), 1.0, 0);
            assert_eq!(draw(arrow, (-500, 0), 1.0, 128), None);
        }

        /// Without moving the user's mouse.
        #[test]
        #[ignore = "needs a desktop that is not locked, with the cursor showing"]
        fn the_cursor_comes_and_goes_on_a_still_picture() {
            let displays = list_displays().unwrap();
            let display = displays.iter().find(|d| Cursor::on(d).is_some());
            let mut source =
                Source::open(&display.expect("a cursor").id, StreamQuality::Native).unwrap();
            let mut next = |show| {
                source.set_show_cursor(show);
                let picture = (0..40).find_map(|_| source.next().unwrap());
                (picture.expect("a picture"), source.drawn)
            };
            assert_eq!(next(false).1, None);
            let (with, drawn) = next(true);
            println!("{drawn:?}");
            assert!(drawn.is_some());
            let (without, drawn) = next(false);
            assert_eq!(drawn, None);
            assert!(nv12(&with) != nv12(&without));
        }

        /// As an encoder sees it.
        fn nv12(picture: &Picture) -> Vec<u8> {
            let (width, height) = (picture.width & !1, picture.height & !1);
            let mut out = vec![0; width * height * 3 / 2];
            match &picture.image {
                Image::Bgra { pixels, stride } => {
                    bgra_to_nv12(pixels, *stride, width, height, &mut out)
                }
                Image::Gpu(picture) => picture.read(&mut out),
            }
            .unwrap();
            out
        }

        /// Turned and with a cursor, on every GPU here that can.
        #[test]
        fn gpus_make_the_same_pictures_as_the_cpu() {
            const WIDTH: usize = 640;
            const HEIGHT: usize = 360;
            let image: Vec<u8> = (0..WIDTH * HEIGHT)
                .flat_map(|i| {
                    let (x, y) = (i % WIDTH, i / WIDTH);
                    [(x * 255 / WIDTH) as u8, (y * 255 / HEIGHT) as u8, 90, 255]
                })
                .collect();
            let arrow = unsafe { LoadCursorW(None, IDC_ARROW) }.unwrap();
            let beam = unsafe { LoadCursorW(None, IDC_IBEAM) }.unwrap();
            for output in outputs() {
                for turns in 0..4 {
                    let size = (WIDTH as u32, HEIGHT as u32);
                    let shown = if turns % 2 == 0 {
                        size
                    } else {
                        (size.1, size.0)
                    };
                    let screen = Gpu::on(&output.adapter)
                        .and_then(|gpu| Screen::new(gpu, size, turns, shown));
                    let mut screen = match screen {
                        Ok(screen) => screen,
                        Err(e) => {
                            println!("skipped a GPU: {e}");
                            break;
                        }
                    };
                    assert_eq!(screen.picture(None), Ok(None));
                    screen.load(&screen.texture_of(&image, size)).unwrap();
                    let (width, height) = screen.size();
                    let mut upright = vec![0; image.len()];
                    copy_turned(&image, WIDTH * 4, turns, width, &mut upright);
                    let edge = (width as i32 - 5, height as i32 - 5);
                    // The last one also shows that cursors leave nothing behind.
                    let cursors = [
                        Some((arrow, (50, 60))),
                        Some((beam, (120, 200))),
                        Some((arrow, edge)),
                        Some((beam, (0, 0))),
                        Some((arrow, (-500, 0))),
                        None,
                    ];
                    for cursor in cursors {
                        let mut want = upright.clone();
                        if let Some((shape, at)) = cursor {
                            draw_cursor(shape, at, 1.0, &mut want, width, &mut None).unwrap();
                        }
                        let mut expected = vec![0; want.len() * 3 / 8];
                        bgra_to_nv12(&want, width * 4, width, height, &mut expected).unwrap();
                        let mut got = vec![0; expected.len()];
                        let picture = screen.picture(cursor).unwrap().unwrap();
                        picture.read(&mut got).unwrap();
                        let wrong = |plane: std::ops::Range<usize>, by: u8| {
                            let pairs = got[plane.clone()].iter().zip(&expected[plane]);
                            pairs.filter(|(a, b)| a.abs_diff(**b) > by).count()
                        };
                        let luma = width * height;
                        let what = format!("turned by {turns}, {cursor:?}");
                        assert_eq!(wrong(0..luma, 3), 0, "{what}");
                        // GPUs place the colours of the cursor's edges a little differently.
                        let colours = wrong(luma..got.len(), 6);
                        assert!(colours < 200, "{what}: {colours}");
                    }
                }
            }
        }

        /// Also of displays on their side.
        #[test]
        fn gpus_scale_whole_pictures_down() {
            let gradient = |width: usize, height: usize| -> Vec<u8> {
                (0..width * height)
                    .flat_map(|i| {
                        let (x, y) = (i % width, i / width);
                        [(x * 255 / width) as u8, (y * 255 / height) as u8, 90, 255]
                    })
                    .collect()
            };
            let image = gradient(960, 540);
            for output in outputs() {
                for turns in 0..4 {
                    let (width, height) = if turns % 2 == 0 {
                        (640, 360)
                    } else {
                        (360, 640)
                    };
                    let small = (width as u32, height as u32);
                    let screen = Gpu::on(&output.adapter)
                        .and_then(|gpu| Screen::new(gpu, (960, 540), turns, small));
                    let mut screen = match screen {
                        Ok(screen) => screen,
                        Err(e) => {
                            println!("skipped a GPU: {e}");
                            break;
                        }
                    };
                    screen.load(&screen.texture_of(&image, (960, 540))).unwrap();
                    let picture = screen.picture(None).unwrap().unwrap();
                    assert_eq!(picture.size(), small);
                    let mut upright = vec![0; width * height * 4];
                    copy_turned(&gradient(640, 360), 640 * 4, turns, width, &mut upright);
                    let mut expected = vec![0; width * height * 3 / 2];
                    bgra_to_nv12(&upright, width * 4, width, height, &mut expected).unwrap();
                    let mut got = vec![0; expected.len()];
                    picture.read(&mut got).unwrap();
                    let off = got.iter().zip(&expected).map(|(a, b)| a.abs_diff(*b)).max();
                    assert!(off <= Some(6), "turned by {turns}: {off:?}");
                }
            }
        }

        #[test]
        #[ignore = "needs a desktop that is not locked, on which something moves"]
        fn duplication_and_gdi_see_the_same() {
            for (display, in_memory) in list_displays()
                .unwrap()
                .into_iter()
                .flat_map(|d| [(d.clone(), false), (d, true)])
            {
                let id = &display.id;
                let mut source = Source::open(id, StreamQuality::Native).unwrap();
                if in_memory {
                    source.in_memory = true;
                    source.dup = None;
                    source.duplicate().unwrap();
                }
                assert!(source.dup.is_some(), "{id}");
                for what in ["the first picture", "a duplicated one"] {
                    let picture = (0..200).find_map(|_| source.next().unwrap());
                    let Some(picture) = picture else {
                        println!("{id}: nothing moved, so there was no {what}");
                        continue;
                    };
                    let gdi = screenshot(&source.display, &source.pool).unwrap();
                    assert_eq!((gdi.width, gdi.height), (picture.width, picture.height));
                    let (gdi, seen) = (nv12(&gdi), nv12(&picture));
                    let same = gdi.iter().zip(&seen);
                    let same = same.filter(|(a, b)| a.abs_diff(**b) < 8).count();
                    let same = same as f64 / gdi.len() as f64;
                    let on_gpu = matches!(picture.image, Image::Gpu(_));
                    println!("{id}, on the GPU: {on_gpu}: {what} is {same} the same");
                    // Something may have moved in between.
                    assert!(same > 0.8, "{id}, {what}: only {same} of it matches");
                }
                assert!(source.dup.is_some(), "{id}");
            }
        }

        /// Flickers a small window on `display` until `stop`, so that every refresh is new.
        fn flicker(display: &DisplayInfo, stop: &AtomicBool) {
            unsafe {
                let window = CreateWindowExW(
                    WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW | WS_EX_TOPMOST,
                    w!("STATIC"),
                    None,
                    WS_POPUP | WS_VISIBLE,
                    display.x,
                    display.y,
                    64,
                    64,
                    None,
                    None,
                    None,
                    None,
                )
                .unwrap();
                let dc = GetDC(Some(window));
                for colour in [BLACKNESS, WHITENESS].into_iter().cycle() {
                    if stop.load(Relaxed) {
                        break;
                    }
                    let _ = PatBlt(dc, 0, 0, 64, 64, colour);
                    let _ = GdiFlush();
                    std::thread::sleep(Duration::from_millis(2));
                }
                ReleaseDC(Some(window), dc);
                let _ = DestroyWindow(window);
            }
        }

        fn compile(entry: &str, model: &str) -> Vec<u8> {
            const SOURCE: &str = "
                float4 corner(uint id : SV_VertexID) : SV_Position {
                    return float4(id == 2 ? 3 : -1, id == 1 ? 3 : -1, 0, 1);
                }
                float4 shade(float4 at : SV_Position) : SV_Target {
                    float4 c = at / 4096;
                    for (int i = 0; i < 200; i++) c = sin(c.yzwx * 3.1 + c);
                    return c;
                }";
            let (entry, model) = (CString::new(entry).unwrap(), CString::new(model).unwrap());
            let mut code = None;
            unsafe {
                D3DCompile(
                    SOURCE.as_ptr().cast(),
                    SOURCE.len(),
                    None,
                    None,
                    None,
                    PCSTR(entry.as_ptr().cast()),
                    PCSTR(model.as_ptr().cast()),
                    0,
                    0,
                    &mut code,
                    None,
                )
                .unwrap();
                let code = code.unwrap();
                std::slice::from_raw_parts(code.GetBufferPointer().cast(), code.GetBufferSize())
                    .to_vec()
            }
        }

        /// Keeps the GPU of the display in `IRIS_GAME_ON` as busy as a game that renders without a
        /// limit: with frames of about 20 ms, queued three deep. With `IRIS_GAME_CAPPED`, frames
        /// take 13 ms and start 60 times a second, for a load of 80%. Ends by itself if nobody stops it.
        #[test]
        #[ignore = "`keeps_up_while_games_play` runs it"]
        fn game() {
            let end = Instant::now() + Duration::from_secs(15);
            let display = std::env::var("IRIS_GAME_ON").unwrap();
            let output = outputs()
                .into_iter()
                .find(|o| from_wide(&o.desc.DeviceName) == display)
                .unwrap();
            let (mut device, mut ctx) = (None, None);
            unsafe {
                D3D11CreateDevice(
                    &output.adapter,
                    D3D_DRIVER_TYPE_UNKNOWN,
                    HMODULE::default(),
                    D3D11_CREATE_DEVICE_FLAG(0),
                    None,
                    D3D11_SDK_VERSION,
                    Some(&mut device),
                    None,
                    Some(&mut ctx),
                )
                .unwrap();
                let (device, ctx) = (device.unwrap(), ctx.unwrap());
                let desc = D3D11_TEXTURE2D_DESC {
                    Width: 4096,
                    Height: 4096,
                    MipLevels: 1,
                    ArraySize: 1,
                    Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                    SampleDesc: DXGI_SAMPLE_DESC {
                        Count: 1,
                        Quality: 0,
                    },
                    Usage: D3D11_USAGE_DEFAULT,
                    BindFlags: D3D11_BIND_RENDER_TARGET.0 as u32,
                    ..Default::default()
                };
                let mut target = None;
                device
                    .CreateTexture2D(&desc, None, Some(&mut target))
                    .unwrap();
                let mut view = None;
                device
                    .CreateRenderTargetView(&target.unwrap(), None, Some(&mut view))
                    .unwrap();
                let (vertex, pixel) = (compile("corner", "vs_5_0"), compile("shade", "ps_5_0"));
                let (mut vs, mut ps) = (None, None);
                device
                    .CreateVertexShader(&vertex, None, Some(&mut vs))
                    .unwrap();
                device
                    .CreatePixelShader(&pixel, None, Some(&mut ps))
                    .unwrap();
                ctx.IASetPrimitiveTopology(D3D11_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
                ctx.VSSetShader(&vs.unwrap(), None);
                ctx.PSSetShader(&ps.unwrap(), None);
                ctx.OMSetRenderTargets(Some(&[view]), None);
                ctx.RSSetViewports(Some(&[D3D11_VIEWPORT {
                    Width: 4096.0,
                    Height: 4096.0,
                    MaxDepth: 1.0,
                    ..Default::default()
                }]));
                let query = D3D11_QUERY_DESC {
                    Query: D3D11_QUERY_EVENT,
                    MiscFlags: 0,
                };
                let frame = |draws: usize| {
                    for _ in 0..draws {
                        ctx.Draw(3, 0);
                    }
                    let mut end = None;
                    device.CreateQuery(&query, Some(&mut end)).unwrap();
                    let end = end.unwrap();
                    ctx.End(&end);
                    ctx.Flush();
                    end
                };
                let finish = |end: &ID3D11Query| {
                    let mut done = 0i32;
                    while done == 0 {
                        let _ = ctx.GetData(end, Some((&raw mut done).cast()), 4, 0);
                        std::thread::sleep(Duration::from_micros(200));
                    }
                };
                finish(&frame(20));
                let began = Instant::now();
                finish(&frame(20));
                let capped = std::env::var_os("IRIS_GAME_CAPPED").is_some();
                let length = if capped { 0.0133 } else { 0.020 };
                let draws = 20.0 * length / began.elapsed().as_secs_f64();
                let mut due = Instant::now();
                let mut queued = VecDeque::new();
                while Instant::now() < end {
                    if capped {
                        due += Duration::from_nanos(1_000_000_000 / 60);
                        std::thread::sleep(due.saturating_duration_since(Instant::now()));
                    }
                    queued.push_back(frame(draws.max(1.0) as usize));
                    if queued.len() == 3 {
                        finish(&queued.pop_front().unwrap());
                    }
                }
                queued.iter().for_each(finish);
            }
        }

        fn encode(encoder: &mut MediaFoundationEncoder, picture: &Picture, at: u64) {
            let mut planes = Vec::new();
            let format = match &picture.image {
                Image::Bgra { pixels, stride } => {
                    planes.push(Plane {
                        data: pixels,
                        stride: *stride,
                    });
                    FrameFormat::Bgra
                }
                Image::Gpu(picture) => FrameFormat::Gpu(picture.clone()),
            };
            let packet = encoder.encode(&Frame {
                format,
                planes: &planes,
                timestamp_us: at,
            });
            packet.unwrap().expect("a packet");
        }

        /// Captures every display, or just that in `IRIS_DISPLAY`, at 60 fps as a host does, and
        /// encodes on another thread.
        #[test]
        #[ignore = "measures this machine: run alone, with --release and --nocapture"]
        fn keeps_up_while_games_play() {
            const WARM: Duration = Duration::from_secs(2);
            const LENGTH: Duration = Duration::from_secs(4);
            const FRAME_TIME: Duration = Duration::from_nanos(1_000_000_000 / 60);
            const EARLY: Duration = Duration::from_millis(4);
            let mut slow = Vec::new();
            let only = std::env::var("IRIS_DISPLAY").ok();
            for display in list_displays().unwrap() {
                if only.as_ref().is_some_and(|id| *id != display.id) {
                    continue;
                }
                // A game on its own lets others use the GPU only between its frames, about 50
                // times a second. Several of them are switched between more often.
                for (games, capped, at_least) in [
                    (0, false, 55.0),
                    (1, true, 55.0),
                    (1, false, 46.0),
                    (4, false, 55.0),
                ] {
                    // Of their own, since GPU priority is also given to whole processes.
                    let mut playing: Vec<_> = (0..games)
                        .map(|_| {
                            let mut game =
                                std::process::Command::new(std::env::current_exe().unwrap());
                            if capped {
                                game.env("IRIS_GAME_CAPPED", "");
                            }
                            game.args(["platform::tests::game", "--ignored"])
                                .env("IRIS_GAME_ON", &display.id)
                                .stdout(std::process::Stdio::null())
                                .spawn()
                                .unwrap()
                        })
                        .collect();
                    let stop = AtomicBool::new(false);
                    let (pictures, encode_next) =
                        std::sync::mpsc::sync_channel::<(Picture, Instant)>(1);
                    let fps = std::thread::scope(|scope| {
                        scope.spawn(|| flicker(&display, &stop));
                        // Games also take 70% of every core.
                        let cores = std::thread::available_parallelism().unwrap().get();
                        for _ in 0..if games > 0 { cores } else { 0 } {
                            scope.spawn(|| {
                                while !stop.load(Relaxed) {
                                    let began = Instant::now();
                                    while began.elapsed() < Duration::from_millis(7) {
                                        std::hint::spin_loop();
                                    }
                                    std::thread::sleep(Duration::from_millis(3));
                                }
                            });
                        }
                        let encoder = scope.spawn(move || {
                            let (first, _) = encode_next.recv().unwrap();
                            let format = match &first.image {
                                Image::Gpu(picture) => FrameFormat::Gpu(picture.clone()),
                                Image::Bgra { .. } => FrameFormat::Bgra,
                            };
                            let config = EncoderConfig {
                                codec: VideoCodec::H264,
                                width: first.width as u32 & !1,
                                height: first.height as u32 & !1,
                                fps: 60,
                                max_kbps: 18_000,
                                min_kbps: 500,
                            };
                            let mut encoder =
                                MediaFoundationEncoder::new(&config, &format).unwrap();
                            let mut took = Vec::new();
                            for (at, (picture, since)) in encode_next.into_iter().enumerate() {
                                encode(&mut encoder, &picture, at as u64);
                                took.push((since, since.elapsed()));
                            }
                            (took, encoder.name().to_string())
                        });
                        let mut source = Source::open(&display.id, StreamQuality::Native).unwrap();
                        // Lets everything get up to speed.
                        let began = Instant::now() + WARM;
                        let end = began + LENGTH;
                        let mut taking = Vec::new();
                        let mut due = Instant::now();
                        let mut asked = due;
                        while Instant::now() < end {
                            let Some(picture) = source.next().unwrap() else {
                                continue;
                            };
                            let now = Instant::now();
                            if asked >= began {
                                taking.push(now - asked);
                            }
                            let _ = pictures.try_send((picture, now));
                            due = (due + FRAME_TIME).max(now);
                            std::thread::sleep((due - now).saturating_sub(EARLY));
                            asked = Instant::now();
                        }
                        drop(pictures);
                        stop.store(true, Relaxed);
                        let (encoded, name) = encoder.join().unwrap();
                        let encoded: Vec<_> = encoded
                            .into_iter()
                            .filter(|(since, _)| (began..end).contains(since))
                            .map(|(_, took)| took)
                            .collect();
                        let fps = encoded.len() as f64 / LENGTH.as_secs_f64();
                        let ms = |mut times: Vec<Duration>| {
                            times.sort();
                            let at = |share: usize| times[(times.len() - 1) * share / 100];
                            format!("{:.1?} (99%: {:.1?})", at(50), at(99))
                        };
                        println!(
                            "{} {}x{} through {} with {games} games{}: {fps:.1} fps, waiting for a picture {}, until its packet {}, {name}",
                            display.id,
                            display.width,
                            display.height,
                            match &source.dup {
                            Some(Duplication::Gpu(..)) => "the GPU",
                            _ => "main memory",
                        },
                            if capped { " at 60 fps" } else { "" },
                            ms(taking),
                            ms(encoded),
                        );
                        assert!(source.dup.is_some(), "GDI took over");
                        fps
                    });
                    for game in &mut playing {
                        game.kill().unwrap();
                        game.wait().unwrap();
                    }
                    if fps < at_least {
                        slow.push(format!(
                            "{} with {games} games, capped: {capped}: {fps:.1} fps",
                            display.id
                        ));
                    }
                }
            }
            assert!(slow.is_empty(), "{slow:?}");
        }
    }
}

#[cfg(target_os = "macos")]
mod platform {
    use std::ffi::c_void;
    use std::sync::atomic::Ordering;
    use std::sync::Arc;

    use iris_proto::protocol::StreamQuality;
    use objc2_core_foundation::CFString;
    use objc2_core_media::{CMTime, CMTimeFlags};
    use objc2_screen_capture_kit::{SCCaptureResolutionType, SCStreamFrameInfoStatus};
    use parking_lot::{Condvar, Mutex};

    use super::{fit_mac, Image, Picture, FIRST_FPS, WAIT};
    use crate::mac::capture::dict_i64;
    use crate::mac::ffi::*;
    use crate::mac::native_scale;
    use crate::mac::stream::{self, OutputType, PixelBuffer, Stream};
    use crate::privacy_screen;

    /// The newest picture that nobody has taken, and the signal that there is one.
    type Latest = Arc<(Mutex<Option<Picture>>, Condvar)>;

    pub struct Source {
        latest: Latest,
        stream: Stream,
        /// The windows of the privacy screen when it was opened, which `stream` leaves out.
        overlays: Vec<u32>,
    }

    impl Source {
        pub fn open(display_id: &str, quality: StreamQuality) -> Result<Self, String> {
            let id: u32 = display_id
                .parse()
                .map_err(|_| format!("no display {display_id}"))?;
            let points = unsafe { CGDisplayBounds(id) }.size;
            let scale = native_scale(id);
            let (width, height) = fit_mac(points.width, points.height, scale, quality);
            log::info!(
                "capturing {width}x{height} of a display with {}x{} points at {scale}x, {quality:?}",
                points.width,
                points.height
            );
            let latest = Latest::default();
            let slot = latest.clone();
            // Before the stream looks for them, so that none is missed.
            let overlays = privacy_screen::window_ids();
            let stream = stream::start(
                id,
                "live",
                &[OutputType::Screen],
                |cfg| unsafe {
                    cfg.setWidth(width);
                    cfg.setHeight(height);
                    // Rounding changes the shape by up to a pixel or two, which would leave black
                    // edges.
                    cfg.setPreservesAspectRatio(false);
                    cfg.setMinimumFrameInterval(frame_interval(FIRST_FPS));
                    // What the encoder takes, with the colours of `bgra_to_nv12`.
                    cfg.setPixelFormat(kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange);
                    cfg.setColorMatrix(
                        &*(kCGDisplayStreamYCbCrMatrix_ITU_R_601_4 as *const CFString),
                    );
                    cfg.setColorSpaceName(&*(kCGColorSpaceSRGB as *const CFString));
                    // Clients show their own pointer, unless they ask for this one.
                    cfg.setShowsCursor(false);
                    // Scales down from all the pixels of a Retina display.
                    cfg.setCaptureResolution(SCCaptureResolutionType::Best);
                    // One to encode, one that the encoder still refers to, one waiting and the
                    // rest to draw on. While all are in use, macOS skips pictures.
                    cfg.setQueueDepth(6);
                },
                move |sample, kind| {
                    if kind != OutputType::Screen {
                        return;
                    }
                    if let Some(picture) = unsafe { read(sample) } {
                        *slot.0.lock() = Some(picture);
                        slot.1.notify_one();
                    }
                },
            )?;
            Ok(Self {
                latest,
                stream,
                overlays,
            })
        }

        /// Whether the privacy screen has come or gone since.
        pub fn is_outdated(&self) -> bool {
            self.overlays != privacy_screen::window_ids()
        }

        pub fn set_show_cursor(&mut self, show: bool) {
            self.stream
                .reconfigure(|cfg| unsafe { cfg.setShowsCursor(show) });
        }

        pub fn set_target_fps(&mut self, fps: u32) {
            self.stream
                .reconfigure(|cfg| unsafe { cfg.setMinimumFrameInterval(frame_interval(fps)) });
        }

        pub fn next(&mut self) -> Result<Option<Picture>, String> {
            let (slot, changed) = &*self.latest;
            let mut slot = slot.lock();
            if slot.is_none() {
                changed.wait_for(&mut slot, WAIT);
            }
            match slot.take() {
                None if self.stream.stopped.load(Ordering::Relaxed) => {
                    Err("macOS stopped the screen capture".into())
                }
                picture => Ok(picture),
            }
        }
    }

    fn frame_interval(fps: u32) -> CMTime {
        CMTime {
            value: 1,
            timescale: fps as i32,
            flags: CMTimeFlags::Valid,
            epoch: 0,
        }
    }

    /// The picture in a sample, if it has a new one.
    unsafe fn read(sample: CMSampleBufferRef) -> Option<Picture> {
        if !CMSampleBufferIsValid(sample) {
            return None;
        }
        let attachments = CMSampleBufferGetSampleAttachmentsArray(sample, false);
        if attachments.is_null() || CFArrayGetCount(attachments) == 0 {
            return None;
        }
        // Only complete frames, whose status is 0, carry new pixels. Idle, blank and suspended
        // displays send others.
        let status = SCStreamFrameInfoStatus as *const _ as *const c_void;
        if dict_i64(CFArrayGetValueAtIndex(attachments, 0), status) != Some(0) {
            return None;
        }
        // SAFETY: ScreenCaptureKit doesn't draw on it again while it is retained.
        let buffer = PixelBuffer::retain(CMSampleBufferGetImageBuffer(sample))?;
        let (width, height) = buffer.size();
        Some(Picture {
            width: width as usize,
            height: height as usize,
            image: Image::PixelBuffer(buffer),
        })
    }
}

#[cfg(not(any(target_os = "windows", target_os = "macos")))]
mod platform {
    use iris_proto::protocol::StreamQuality;

    pub struct Source;

    impl Source {
        pub fn open(_: &str, _: StreamQuality) -> Result<Self, String> {
            Err("screen capture is not supported on this OS".into())
        }

        pub fn set_show_cursor(&mut self, _: bool) {}

        pub fn set_target_fps(&mut self, _: u32) {}

        pub fn next(&mut self) -> Result<Option<super::Picture>, String> {
            std::thread::sleep(super::WAIT);
            Ok(None)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn displays_too_big_for_h264_are_scaled_down() {
        for size in [(1920, 1080), (3840, 2160), (2160, 3840), (1366, 768)] {
            assert_eq!(fit(size.0, size.1), size);
        }
        assert_eq!(fit(5120, 1440), (4096, 1152));
        assert_eq!(fit(7680, 4320), (4096, 2304));
        let (w, h) = fit(4096, 4096);
        assert!(w == h && w * h <= 4096 * 2304 && w > 3000, "{w}x{h}");
    }

    #[test]
    fn macs_are_captured_in_points_up_to_a_limit() {
        for (points, want) in [
            ((1710.0, 1112.0), (1710, 1112)),
            ((1512.0, 982.0), (1512, 982)),
            ((1728.0, 1117.0), (1728, 1116)),
            ((1920.0, 1080.0), (1920, 1080)),
            ((2560.0, 1600.0), (2560, 1600)),
            ((3840.0, 2160.0), (2698, 1516)),
            ((2160.0, 3840.0), (1516, 2698)),
            ((3440.0, 1440.0), (3128, 1308)),
        ] {
            for density in [1.0, 2.0] {
                let got = fit_mac(points.0, points.1, density, StreamQuality::Balanced);
                assert_eq!(got, want, "{points:?}");
            }
        }
    }

    const QUALITIES: [StreamQuality; 3] = [
        StreamQuality::Balanced,
        StreamQuality::Sharp,
        StreamQuality::Native,
    ];

    #[test]
    fn sharper_macs_get_more_pixels_but_never_more_than_they_have() {
        for (width, height, density, want) in [
            (
                1710.0,
                1112.0,
                2.0,
                [(1710, 1112), (3136, 2040), (3420, 2224)],
            ),
            (
                1512.0,
                982.0,
                2.0,
                [(1512, 982), (3024, 1964), (3024, 1964)],
            ),
            (1920.0, 1080.0, 1.0, [(1920, 1080); 3]),
            (2560.0, 1440.0, 1.0, [(2560, 1440); 3]),
            (
                3840.0,
                2160.0,
                1.0,
                [(2698, 1516), (3372, 1896), (3840, 2160)],
            ),
            // More than H.264 can hold.
            (
                2560.0,
                1440.0,
                2.0,
                [(2560, 1440), (3372, 1896), (4096, 2304)],
            ),
        ] {
            let got = QUALITIES.map(|quality| fit_mac(width, height, density, quality));
            assert_eq!(got, want, "{width}x{height} at {density}x");
        }
    }

    #[test]
    fn only_big_windows_displays_are_scaled_down() {
        for (width, height, want) in [
            (1920, 1080, [(1920, 1080); 3]),
            (1920, 1200, [(1920, 1200); 3]),
            (2560, 1440, [(2560, 1440); 3]),
            (3840, 2160, [(2560, 1440), (3200, 1800), (3840, 2160)]),
            (2160, 3840, [(1440, 2560), (1800, 3200), (2160, 3840)]),
            // Those of Retina Macs, under Windows.
            (3420, 2224, [(2380, 1548), (2976, 1934), (3420, 2224)]),
            (3024, 1964, [(2382, 1546), (2978, 1934), (3024, 1964)]),
        ] {
            let got = QUALITIES.map(|quality| fit_windows(width, height, quality));
            assert_eq!(got, want, "{width}x{height}");
        }
    }

    #[test]
    fn cursors_are_cut_off_at_the_edges() {
        assert_eq!(inside(10, 32, 100), 0..32);
        assert_eq!(inside(-5, 32, 100), 5..32);
        assert_eq!(inside(90, 32, 100), 0..10);
        assert_eq!(inside(-5, 32, 10), 5..15);
        assert!(inside(-32, 32, 100).is_empty());
        assert!(inside(100, 32, 100).is_empty());
    }

    #[test]
    fn copies_drop_padding_and_turn_the_picture() {
        // Two rows of three pixels, and padding that must not show.
        let from: Vec<u8> = [1, 2, 3, 99, 4, 5, 6]
            .iter()
            .flat_map(|&p| [p; 4])
            .collect();
        for (turns, width, want) in [
            (0, 3, [1, 2, 3, 4, 5, 6]),
            (1, 2, [4, 1, 5, 2, 6, 3]),
            (2, 3, [6, 5, 4, 3, 2, 1]),
            (3, 2, [3, 6, 2, 5, 1, 4]),
        ] {
            let mut out = [0; 24];
            copy_turned(&from, 16, turns, width, &mut out);
            assert_eq!(
                out.as_slice(),
                want.map(|p| [p; 4]).as_flattened(),
                "{turns}"
            );
        }
        // Bigger than the squares it works in: four turns end where they began.
        let (width, height) = (70, 41);
        let picture: Vec<u8> = (0..width * height * 4).map(|i| (i % 251) as u8).collect();
        let mut turned = picture.clone();
        for side in [height, width, height, width] {
            let pitch = turned.len() / side;
            let from = turned.clone();
            copy_turned(&from, pitch, 1, side, &mut turned);
        }
        assert!(turned == picture);
    }

    #[test]
    fn pictures_give_their_memory_back() {
        let pool = Pool::default();
        let first = pool.pixels(8, |out| out.fill(1));
        let (at, clone) = (first.as_ptr(), first.clone());
        drop(first);
        assert_ne!(pool.pixels(8, |out| out.fill(2)).as_ptr(), at);
        assert_eq!(*clone, [1; 8]);
        drop(clone);
        assert_eq!(pool.pixels(8, |_| {}).as_ptr(), at);
    }

    #[cfg(any(target_os = "windows", target_os = "macos"))]
    #[test]
    #[ignore = "needs a desktop that is not locked"]
    fn captures_every_display_in_turn() {
        let displays = crate::displays::list_displays().unwrap();
        let mut capturer = ScreenCapturer::new(&displays[0].id).unwrap();
        // And back to the first.
        for d in displays.iter().chain(&displays[..1]) {
            let started = Instant::now();
            capturer.switch_display(&d.id).unwrap();
            let frame = (0..40)
                .find_map(|_| capturer.next_frame().unwrap())
                .expect("a frame, even of a still display");
            println!(
                "{}: {}x{} after {:?}",
                d.id,
                frame.width,
                frame.height,
                started.elapsed()
            );
            assert!(frame.width % 2 == 0 && frame.height % 2 == 0);
            match frame.image {
                Image::Bgra { pixels, stride } => {
                    let rows = pixels.chunks(stride).count();
                    assert!(rows >= frame.height as usize && stride >= frame.width as usize * 4);
                }
                #[cfg(windows)]
                Image::Gpu(picture) => assert_eq!(picture.size(), (frame.width, frame.height)),
                #[cfg(target_os = "macos")]
                Image::PixelBuffer(picture) => {
                    assert_eq!(picture.size(), (frame.width, frame.height))
                }
            }
        }
        for quality in QUALITIES {
            capturer.set_quality(quality).unwrap();
            let frame = (0..40)
                .find_map(|_| capturer.next_frame().unwrap())
                .expect("a frame in the new size");
            println!("{quality:?}: {}x{}", frame.width, frame.height);
        }
        assert!(capturer.switch_display("nowhere").is_err());
        assert!(capturer.next_frame().is_err());
        capturer.switch_display(&displays[0].id).unwrap();
    }
}
