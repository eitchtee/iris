//! Captures one display at a time as BGRA frames, and moves between displays without its user
//! having to start over.

use std::ops::Deref;
use std::sync::Arc;
use std::time::{Duration, Instant};

use bytes::Bytes;
use parking_lot::Mutex;

/// How long [`ScreenCapturer::next_frame`] waits for the picture to change.
const WAIT: Duration = Duration::from_millis(8);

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
#[derive(Default, Clone)]
struct Pool(Arc<Mutex<Vec<Vec<u8>>>>);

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

struct Pooled {
    bytes: Vec<u8>,
    pool: Pool,
}

impl AsRef<[u8]> for Pooled {
    fn as_ref(&self) -> &[u8] {
        &self.bytes
    }
}

impl Drop for Pooled {
    fn drop(&mut self) {
        let mut pool = self.pool.0.lock();
        if pool.len() < Pool::KEEP {
            pool.push(std::mem::take(&mut self.bytes));
        }
    }
}

/// A picture of a display. Both sides are even.
#[derive(Debug, Clone)]
pub struct CapturedFrame {
    pub width: u32,
    pub height: u32,
    /// Bytes from one row to the next.
    pub stride: usize,
    /// The alpha bytes have no meaning.
    pub bgra: Pixels,
    /// Since the capturer was created.
    pub timestamp_us: u64,
}

struct Picture {
    width: usize,
    height: usize,
    stride: usize,
    bgra: Pixels,
}

/// Must stay on the thread that created it.
pub struct ScreenCapturer {
    /// `None` after a failed switch.
    source: Option<platform::Source>,
    started: Instant,
}

impl ScreenCapturer {
    /// `display_id` is one that [`list_displays`](crate::displays::list_displays) returned.
    pub fn new(display_id: &str) -> Result<Self, String> {
        Ok(Self {
            source: Some(platform::Source::open(display_id)?),
            started: Instant::now(),
        })
    }

    /// Captures another display from now on, or the same one with its new settings. The next
    /// frame shows all of it, even if nothing on it changes.
    pub fn switch_display(&mut self, display_id: &str) -> Result<(), String> {
        // First, because Windows doesn't let one process capture a display twice.
        self.source = None;
        self.source = Some(platform::Source::open(display_id)?);
        Ok(())
    }

    /// The display as it is now. `None` if it didn't change for a moment.
    pub fn next_frame(&mut self) -> Result<Option<CapturedFrame>, String> {
        let source = self.source.as_mut().ok_or("no display is being captured")?;
        let picture = source.next()?;
        Ok(picture.map(|p| CapturedFrame {
            // An odd last row or column is left out.
            width: p.width as u32 & !1,
            height: p.height as u32 & !1,
            stride: p.stride,
            bgra: p.bgra,
            timestamp_us: self.started.elapsed().as_micros() as u64,
        }))
    }
}

/// The size to capture a `width`x`height` display at, so that H.264 can hold it: up to 4096
/// pixels a side and as many in total as 4096x2304.
#[cfg(any(target_os = "windows", target_os = "macos", test))]
fn fit(width: usize, height: usize) -> (usize, usize) {
    let (w, h) = (width as f64, height as f64);
    let scale = (4096.0 / w.max(h)).min((4096.0 * 2304.0 / (w * h)).sqrt());
    if scale >= 1.0 {
        return (width, height);
    }
    ((w * scale) as usize & !1, (h * scale) as usize & !1)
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

/// Desktop Duplication, and GDI where that isn't available: over Remote Desktop, while another
/// program has the display, and for displays too big for H.264.
#[cfg(target_os = "windows")]
mod platform {
    use std::time::{Duration, Instant};

    use iris_proto::protocol::DisplayInfo;
    use windows::Win32::Foundation::E_UNEXPECTED;
    use windows::Win32::Graphics::Direct3D11::{
        ID3D11Texture2D, D3D11_MAPPED_SUBRESOURCE, D3D11_MAP_READ, D3D11_TEXTURE2D_DESC,
    };
    use windows::Win32::Graphics::Dxgi::{
        IDXGIResource, DXGI_ERROR_WAIT_TIMEOUT, DXGI_OUTDUPL_FRAME_INFO,
    };
    use windows::Win32::Graphics::Gdi::{
        CreateCompatibleDC, CreateDIBSection, DeleteDC, DeleteObject, GdiFlush, GetDC, ReleaseDC,
        SelectObject, SetBrushOrgEx, SetStretchBltMode, StretchBlt, BITMAPINFO, BITMAPINFOHEADER,
        BI_RGB, COLORONCOLOR, DIB_RGB_COLORS, HALFTONE, SRCCOPY,
    };

    use super::{copy_turned, fit, Picture, Pixels, Pool, WAIT};
    use crate::displays::{list_displays, PhysicalPixels};
    use crate::hw_encoder::prioritize;
    use crate::win::capture::{open_dup, Dup};
    use crate::win::{cast, follow_input_desktop, from_wide, outputs};
    use crate::win_desktop::{self, is_running_as_system};

    /// GDI doesn't say when the picture changes, so it is compared at this interval.
    const GDI_INTERVAL: Duration = Duration::from_millis(16);
    /// How often Desktop Duplication is tried again while GDI stands in for it.
    const RETRY: Duration = Duration::from_secs(3);

    pub struct Source {
        display: DisplayInfo,
        dup: Option<Dup>,
        /// How many quarters clockwise the display is turned from what `dup` sees.
        turns: usize,
        /// `dup` has just been opened.
        first: bool,
        retry_at: Instant,
        /// What GDI last saw, and when.
        last: Option<Pixels>,
        looked: Instant,
        pool: Pool,
    }

    impl Source {
        pub fn open(display_id: &str) -> Result<Self, String> {
            let mut displays = list_displays()?.into_iter();
            let display = displays
                .find(|d| d.id == display_id)
                .ok_or_else(|| format!("no display {display_id}"))?;
            let mut source = Self {
                display,
                dup: None,
                turns: 0,
                first: true,
                retry_at: Instant::now(),
                last: None,
                looked: Instant::now(),
                pool: Pool::default(),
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
            let mut dup = open_dup(&output)?;
            // Counts from 1, and 0 means unspecified.
            self.turns = output.desc.Rotation.0.saturating_sub(1) as usize;
            if self.turns % 2 == 1 {
                unturn(&mut dup).map_err(|e| format!("a staging texture: {e}"))?;
            }
            // Or the copy of each image waits until a game has drawn its frame.
            if let Err(e) = unsafe { dup.ctx.GetDevice() }.and_then(|d| prioritize(&d)) {
                log::debug!("capturing gets no GPU priority: {e}");
            }
            self.dup = Some(dup);
            self.first = true;
            log::info!("capturing {} with Desktop Duplication", self.display.id);
            Ok(())
        }

        pub fn next(&mut self) -> Result<Option<Picture>, String> {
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
            let Some(dup) = &self.dup else {
                return self.next_gdi();
            };
            // Duplication only has what is drawn after it starts, and black until then.
            if std::mem::take(&mut self.first) {
                let whole = screenshot(&self.display, &self.pool)
                    .filter(|p| (p.width, p.height) == size(dup, self.turns));
                if whole.is_some() {
                    return Ok(whole);
                }
            }
            match duplicated(dup, self.turns, &self.pool) {
                Ok(picture) => Ok(picture),
                // A desktop switch, a UAC prompt or a new display mode.
                Err(e) => {
                    log::info!("Desktop Duplication was interrupted: {e}");
                    self.dup = None;
                    self.last = None;
                    self.retry_at = Instant::now();
                    Ok(None)
                }
            }
        }

        fn next_gdi(&mut self) -> Result<Option<Picture>, String> {
            std::thread::sleep(GDI_INTERVAL.saturating_sub(self.looked.elapsed()));
            self.looked = Instant::now();
            match screenshot(&self.display, &self.pool) {
                Some(picture) if self.last.as_deref() != Some(&*picture.bgra) => {
                    self.last = Some(picture.bgra.clone());
                    Ok(Some(picture))
                }
                Some(_) => Ok(None),
                None if list_displays()?.iter().any(|d| d.id == self.display.id) => {
                    // The secure desktop is showing, which only the system may look at.
                    Ok(None)
                }
                None => Err(format!("{} is gone", self.display.id)),
            }
        }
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

    fn duplicated(d: &Dup, turns: usize, pool: &Pool) -> Result<Option<Picture>, String> {
        let mut info = DXGI_OUTDUPL_FRAME_INFO::default();
        let mut image: Option<IDXGIResource> = None;
        unsafe {
            match d
                .dup
                .AcquireNextFrame(WAIT.as_millis() as u32, &mut info, &mut image)
            {
                Ok(()) => {}
                Err(e) if e.code() == DXGI_ERROR_WAIT_TIMEOUT => return Ok(None),
                Err(e) => return Err(e.to_string()),
            }
            let picture = match &image {
                // Without a present time, there is no new image: only the pointer moved.
                Some(image) if info.LastPresentTime != 0 => copy(d, turns, pool, image).map(Some),
                _ => Ok(None),
            };
            drop(image);
            d.dup.ReleaseFrame().map_err(|e| e.to_string())?;
            picture
        }
    }

    unsafe fn copy(
        d: &Dup,
        turns: usize,
        pool: &Pool,
        image: &IDXGIResource,
    ) -> Result<Picture, String> {
        let texture: ID3D11Texture2D = cast(image)?;
        d.ctx.CopyResource(&d.staging, &texture);
        let mut map = D3D11_MAPPED_SUBRESOURCE::default();
        d.ctx
            .Map(&d.staging, 0, D3D11_MAP_READ, 0, Some(&mut map))
            .map_err(|e| format!("Map: {e}"))?;
        let (row, rows) = (d.width as usize * 4, d.height as usize);
        let pitch = map.RowPitch as usize;
        // SAFETY: while mapped, there are `rows` rows of `pitch` bytes, the last of which may end
        // without its padding.
        let mapped = std::slice::from_raw_parts(map.pData as *const u8, pitch * (rows - 1) + row);
        let (width, height) = size(d, turns);
        let bgra = pool.pixels(row * rows, |out| {
            copy_turned(mapped, pitch, turns, width, out)
        });
        d.ctx.Unmap(&d.staging, 0);
        Ok(Picture {
            width,
            height,
            stride: width * 4,
            bgra,
        })
    }

    /// `None` when this process may not see the current desktop.
    fn screenshot(display: &DisplayInfo, pool: &Pool) -> Option<Picture> {
        let _dpi = PhysicalPixels::enter();
        let (from_w, from_h) = (display.width as usize, display.height as usize);
        let (width, height) = fit(from_w, from_h);
        let info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: width as i32,
                // Top row first.
                biHeight: -(height as i32),
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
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
            picture.map(|bgra| Picture {
                width,
                height,
                stride: width * 4,
                bgra,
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
            CreateWindowExW, DestroyWindow, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST,
            WS_POPUP, WS_VISIBLE,
        };

        use super::*;
        use crate::encoder_trait::{EncoderConfig, Frame, FrameFormat, Plane, VideoEncoder};
        use crate::hw_encoder::MediaFoundationEncoder;

        #[test]
        #[ignore = "needs a desktop that is not locked, on which something moves"]
        fn duplication_and_gdi_see_the_same() {
            for display in list_displays().unwrap() {
                let id = &display.id;
                let mut source = Source::open(id).unwrap();
                assert!(source.dup.is_some(), "{id}");
                for what in ["the first picture", "a duplicated one"] {
                    let picture = (0..200).find_map(|_| source.next().unwrap());
                    let Some(picture) = picture else {
                        println!("{id}: nothing moved, so there was no {what}");
                        continue;
                    };
                    let gdi = screenshot(&source.display, &source.pool).unwrap();
                    assert_eq!((gdi.width, gdi.height), (picture.width, picture.height));
                    let near = |(a, b): (&u8, &u8)| a.abs_diff(*b) < 8;
                    let same = gdi.bgra.chunks(4).zip(picture.bgra.chunks(4));
                    let same = same.filter(|(a, b)| a[..3].iter().zip(&b[..3]).all(near));
                    let same = same.count() as f64 / (gdi.width * gdi.height) as f64;
                    println!(
                        "{id}, turned by {}: {what} is {same} the same",
                        source.turns
                    );
                    // Something may have moved in between.
                    assert!(same > 0.8, "{id}, {what}: only {same} of the pixels match");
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

        /// Keeps the GPU of the first display as busy as a game that renders without a limit: with
        /// frames of about 20 ms, queued three deep. Ends by itself if nobody stops it.
        #[test]
        #[ignore = "`keeps_up_while_games_play` runs it"]
        fn game() {
            let end = Instant::now() + Duration::from_secs(15);
            let display = list_displays().unwrap().remove(0);
            let output = outputs()
                .into_iter()
                .find(|o| from_wide(&o.desc.DeviceName) == display.id)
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
                let draws = 20.0 * 0.020 / began.elapsed().as_secs_f64();
                let mut queued = VecDeque::new();
                while Instant::now() < end {
                    queued.push_back(frame(draws.max(1.0) as usize));
                    if queued.len() == 3 {
                        finish(&queued.pop_front().unwrap());
                    }
                }
                queued.iter().for_each(finish);
            }
        }

        /// Captures at 60 fps as a host does, and encodes on another thread.
        #[test]
        #[ignore = "measures this machine: run alone, with --release and --nocapture"]
        fn keeps_up_while_games_play() {
            const LENGTH: Duration = Duration::from_secs(5);
            const FRAME_TIME: Duration = Duration::from_nanos(1_000_000_000 / 60);
            let display = list_displays().unwrap().remove(0);
            // A game on its own lets others use the GPU only between its frames, about 50 times a
            // second. Several of them are switched between more often.
            for (games, at_least) in [(0, 55.0), (1, 46.0), (4, 55.0)] {
                // Of their own, since GPU priority is also given to whole processes.
                let mut playing: Vec<_> = (0..games)
                    .map(|_| {
                        std::process::Command::new(std::env::current_exe().unwrap())
                            .args(["platform::tests::game", "--ignored"])
                            .stdout(std::process::Stdio::null())
                            .spawn()
                            .unwrap()
                    })
                    .collect();
                let stop = AtomicBool::new(false);
                let (pictures, encode) = std::sync::mpsc::sync_channel::<Picture>(1);
                let fps = std::thread::scope(|scope| {
                    scope.spawn(|| flicker(&display, &stop));
                    let encoder = scope.spawn(move || {
                        let first = encode.recv().unwrap();
                        let mut encoder = MediaFoundationEncoder::new(&EncoderConfig {
                            width: first.width as u32,
                            height: first.height as u32,
                            fps: 60,
                            max_kbps: 35_000,
                            min_kbps: 500,
                        })
                        .unwrap();
                        let mut took = Vec::new();
                        for picture in encode {
                            let began = Instant::now();
                            let planes = [Plane {
                                data: &picture.bgra,
                                stride: picture.stride,
                            }];
                            encoder
                                .encode(&Frame {
                                    format: FrameFormat::Bgra,
                                    planes: &planes,
                                    timestamp_us: took.len() as u64,
                                })
                                .unwrap();
                            took.push(began.elapsed());
                        }
                        took
                    });
                    let mut source = Source::open(&display.id).unwrap();
                    // Lets everything get up to speed.
                    let warm = Instant::now() + Duration::from_secs(2);
                    while Instant::now() < warm {
                        if let Some(picture) = source.next().unwrap() {
                            let _ = pictures.try_send(picture);
                        }
                    }
                    let (mut taking, mut count) = (Vec::new(), 0);
                    let began = Instant::now();
                    let mut due = began;
                    let mut asked = began;
                    while began.elapsed() < LENGTH {
                        let Some(picture) = source.next().unwrap() else {
                            continue;
                        };
                        count += 1;
                        taking.push(asked.elapsed());
                        let _ = pictures.try_send(picture);
                        let now = Instant::now();
                        due = (due + FRAME_TIME).max(now);
                        std::thread::sleep(due - now);
                        asked = Instant::now();
                    }
                    let fps = count as f64 / began.elapsed().as_secs_f64();
                    drop(pictures);
                    stop.store(true, Relaxed);
                    let encoding = encoder.join().unwrap();
                    let ms = |mut times: Vec<Duration>| {
                        times.sort();
                        let at = |share: usize| times[(times.len() - 1) * share / 100];
                        format!("{:.1?} (99%: {:.1?})", at(50), at(99))
                    };
                    println!(
                        "{}x{} with {games} games: {fps:.1} fps, capturing {}, encoding {} of {}",
                        display.width,
                        display.height,
                        ms(taking),
                        encoding.len(),
                        ms(encoding),
                    );
                    assert!(source.dup.is_some(), "GDI took over");
                    fps
                });
                for game in &mut playing {
                    game.kill().unwrap();
                    game.wait().unwrap();
                }
                assert!(fps >= at_least, "{fps:.1} fps");
            }
        }
    }
}

#[cfg(target_os = "macos")]
mod platform {
    use std::ffi::c_void;
    use std::sync::atomic::Ordering;
    use std::sync::Arc;

    use objc2_core_foundation::CFString;
    use objc2_core_media::{CMTime, CMTimeFlags};
    use objc2_screen_capture_kit::{SCCaptureResolutionType, SCStreamFrameInfoStatus};
    use parking_lot::{Condvar, Mutex};

    use super::{fit, Picture, Pool, WAIT};
    use crate::mac::capture::dict_i64;
    use crate::mac::ffi::*;
    use crate::mac::native_scale;
    use crate::mac::stream::{self, OutputType, Stream};

    /// The newest picture that nobody has taken, and the signal that there is one.
    type Latest = Arc<(Mutex<Option<Picture>>, Condvar)>;

    pub struct Source {
        latest: Latest,
        stream: Stream,
    }

    impl Source {
        pub fn open(display_id: &str) -> Result<Self, String> {
            let id: u32 = display_id
                .parse()
                .map_err(|_| format!("no display {display_id}"))?;
            let points = unsafe { CGDisplayBounds(id) }.size;
            let scale = native_scale(id);
            let (width, height) = fit(
                (points.width * scale).round() as usize & !1,
                (points.height * scale).round() as usize & !1,
            );
            let latest = Latest::default();
            let slot = latest.clone();
            let pool = Pool::default();
            let stream = stream::start(
                id,
                "live",
                &[OutputType::Screen],
                |cfg| unsafe {
                    cfg.setWidth(width);
                    cfg.setHeight(height);
                    cfg.setMinimumFrameInterval(CMTime {
                        value: 1,
                        timescale: 60,
                        flags: CMTimeFlags::Valid,
                        epoch: 0,
                    });
                    cfg.setPixelFormat(kCVPixelFormatType_32BGRA);
                    cfg.setColorSpaceName(&*(kCGColorSpaceSRGB as *const CFString));
                    // Clients show their own pointer.
                    cfg.setShowsCursor(false);
                    cfg.setCaptureResolution(SCCaptureResolutionType::Best);
                },
                move |sample, kind| {
                    if kind != OutputType::Screen {
                        return;
                    }
                    if let Some(picture) = unsafe { read(sample, &pool) } {
                        *slot.0.lock() = Some(picture);
                        slot.1.notify_one();
                    }
                },
            )?;
            Ok(Self { latest, stream })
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

    /// Copies the picture out of a sample, if it has a new one.
    unsafe fn read(sample: CMSampleBufferRef, pool: &Pool) -> Option<Picture> {
        if !CMSampleBufferIsValid(sample) {
            return None;
        }
        let attachments = CMSampleBufferGetSampleAttachmentsArray(sample, false);
        if attachments.is_null() || CFArrayGetCount(attachments) == 0 {
            return None;
        }
        // Only complete frames, whose status is 0, carry new pixels.
        let status = SCStreamFrameInfoStatus as *const _ as *const c_void;
        if dict_i64(CFArrayGetValueAtIndex(attachments, 0), status) != Some(0) {
            return None;
        }
        let buffer = CMSampleBufferGetImageBuffer(sample);
        if buffer.is_null()
            || CVPixelBufferLockBaseAddress(buffer, kCVPixelBufferLock_ReadOnly) != 0
        {
            return None;
        }
        let (width, height) = (
            CVPixelBufferGetWidth(buffer),
            CVPixelBufferGetHeight(buffer),
        );
        let stride = CVPixelBufferGetBytesPerRow(buffer);
        let base = CVPixelBufferGetBaseAddress(buffer);
        let len = stride * height;
        let bgra = (!base.is_null()).then(|| {
            // SAFETY: while locked, there are `height` rows of `stride` bytes.
            let shot = std::slice::from_raw_parts(base.cast::<u8>(), len);
            pool.pixels(len, |out| out.copy_from_slice(shot))
        });
        CVPixelBufferUnlockBaseAddress(buffer, kCVPixelBufferLock_ReadOnly);
        Some(Picture {
            width,
            height,
            stride,
            bgra: bgra?,
        })
    }
}

#[cfg(not(any(target_os = "windows", target_os = "macos")))]
mod platform {
    pub struct Source;

    impl Source {
        pub fn open(_: &str) -> Result<Self, String> {
            Err("screen capture is not supported on this OS".into())
        }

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
            let rows = frame.bgra.chunks(frame.stride).count();
            assert!(rows >= frame.height as usize && frame.stride >= frame.width as usize * 4);
        }
        assert!(capturer.switch_display("nowhere").is_err());
        assert!(capturer.next_frame().is_err());
        capturer.switch_display(&displays[0].id).unwrap();
    }
}
