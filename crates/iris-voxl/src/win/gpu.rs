//! Keeps pictures in the memory of the GPU that shows them, all the way from Desktop Duplication
//! to the encoder: the cursor, turning and NV12 are all done there. Reading a picture back would
//! wait for the game that keeps the GPU busy, and converting it would compete for the CPU.

use std::fmt;
use std::mem::ManuallyDrop;
use std::sync::{Arc, Once, Weak};

use parking_lot::Mutex;
use windows::core::{Error, IUnknown_Vtbl, Interface, PCWSTR};
use windows::Wdk::Graphics::Direct3D::{
    D3DKMTSetProcessSchedulingPriorityClass, D3DKMT_SCHEDULINGPRIORITYCLASS_REALTIME,
};
use windows::Win32::Foundation::{
    CloseHandle, GetLastError, ERROR_SUCCESS, HANDLE, HMODULE, LUID, RECT,
};
use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_UNKNOWN;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_NV12, DXGI_RATIONAL, DXGI_SAMPLE_DESC,
};
use windows::Win32::Graphics::Dxgi::{IDXGIAdapter1, IDXGIDevice, IDXGISurface1};
use windows::Win32::Security::{
    AdjustTokenPrivileges, LookupPrivilegeValueW, LUID_AND_ATTRIBUTES, SE_INC_BASE_PRIORITY_NAME,
    SE_PRIVILEGE_ENABLED, TOKEN_ADJUST_PRIVILEGES, TOKEN_PRIVILEGES,
};
use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
use windows::Win32::UI::WindowsAndMessaging::{DrawIconEx, DI_NORMAL, HCURSOR, HICON};

use crate::live_capture::{inside, measure};

/// Pictures to keep textures for: as many as a stream has in use at once, and one or two that
/// the encoder has not let go of.
const PICTURES: usize = 8;

/// Names the step that failed.
pub(crate) trait Context<T> {
    fn context(self, operation: &str) -> Result<T, String>;
}

impl<T> Context<T> for windows::core::Result<T> {
    fn context(self, operation: &str) -> Result<T, String> {
        self.map_err(|e| format!("{operation}: {e}"))
    }
}

/// How many references there are to a COM object.
pub(crate) fn references(object: &impl Interface) -> u32 {
    let raw = object.clone().into_raw();
    // SAFETY: every COM object starts with a pointer to IUnknown's functions, and this gives
    // back the reference that `clone` took.
    unsafe { ((**raw.cast::<*const IUnknown_Vtbl>()).Release)(raw) }
}

/// Has the GPU do the work of `device` before that of games. This also puts the whole process
/// in the realtime class, without which the priority of a device makes no difference. Windows
/// refuses that to users who are not elevated, who then go without.
pub(crate) fn prioritize(device: &ID3D11Device) {
    static WARNED: Once = Once::new();
    if let Err(e) = try_prioritize(device) {
        // Devices are made again on every change of display or resolution.
        WARNED.call_once(|| log::warn!("no realtime GPU priority: {e}"));
    }
}

fn try_prioritize(device: &ID3D11Device) -> windows::core::Result<()> {
    // Windows itself decides below whether this was needed.
    if let Err(e) = enable_privilege(SE_INC_BASE_PRIORITY_NAME) {
        log::debug!("cannot enable SeIncreaseBasePriorityPrivilege: {e}");
    }
    unsafe {
        // The highest there is.
        device.cast::<IDXGIDevice>()?.SetGPUThreadPriority(7)?;
        D3DKMTSetProcessSchedulingPriorityClass(
            GetCurrentProcess(),
            D3DKMT_SCHEDULINGPRIORITYCLASS_REALTIME,
        )
        .ok()
    }
}

/// Enables a privilege that the user of this process holds, for the whole process.
fn enable_privilege(name: PCWSTR) -> windows::core::Result<()> {
    let mut privileges = TOKEN_PRIVILEGES {
        PrivilegeCount: 1,
        Privileges: [LUID_AND_ATTRIBUTES {
            Attributes: SE_PRIVILEGE_ENABLED,
            ..Default::default()
        }],
    };
    // SAFETY: `name` is a constant of Windows, and the token is closed once.
    unsafe {
        LookupPrivilegeValueW(None, name, &mut privileges.Privileges[0].Luid)?;
        let mut token = HANDLE::default();
        OpenProcessToken(GetCurrentProcess(), TOKEN_ADJUST_PRIVILEGES, &mut token)?;
        let adjusted = AdjustTokenPrivileges(token, false, Some(&privileges), 0, None, None);
        // It also succeeds without the privilege, and tells only here.
        let error = GetLastError();
        let _ = CloseHandle(token);
        adjusted?;
        if error != ERROR_SUCCESS {
            return Err(Error::from(error));
        }
    }
    Ok(())
}

/// The device of a capture and its encoder, because a device can't use the textures of another.
/// The others in this process share it too, except on AMD's GPUs.
pub(crate) struct Gpu {
    pub(crate) device: ID3D11Device,
    context: ID3D11DeviceContext,
    pub(crate) luid: LUID,
}

// SAFETY: devices are free-threaded, and `SetMultithreadProtected` makes the context so.
unsafe impl Send for Gpu {}
unsafe impl Sync for Gpu {}

/// AMD's encoders mix up the pictures and packets of sessions that share a device: clients would
/// see each other's. Locking the device doesn't prevent it.
const AMD: u32 = 0x1002;

static GPUS: Mutex<Vec<Weak<Gpu>>> = Mutex::new(Vec::new());

impl Gpu {
    /// Another one every time on AMD's GPUs.
    pub(crate) fn on(adapter: &IDXGIAdapter1) -> Result<Arc<Self>, String> {
        let desc = unsafe { adapter.GetDesc1() }.context("GetDesc1")?;
        let luid = desc.AdapterLuid;
        let mut gpus = GPUS.lock();
        gpus.retain(|gpu| gpu.strong_count() > 0);
        let mut open = gpus.iter().filter_map(Weak::upgrade);
        if let Some(gpu) =
            open.find(|gpu| gpu.luid == luid && desc.VendorId != AMD && !gpu.is_lost())
        {
            return Ok(gpu);
        }
        let (mut device, mut context) = (None, None);
        unsafe {
            D3D11CreateDevice(
                adapter,
                D3D_DRIVER_TYPE_UNKNOWN,
                HMODULE::default(),
                // GDI needs BGRA.
                D3D11_CREATE_DEVICE_VIDEO_SUPPORT | D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                None,
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut context),
            )
        }
        .context("D3D11CreateDevice")?;
        let device: ID3D11Device = device.ok_or("no D3D11 device")?;
        // Encoders call it from their own threads.
        let threads: ID3D11Multithread = device.cast().context("ID3D11Multithread")?;
        let _ = unsafe { threads.SetMultithreadProtected(true) };
        prioritize(&device);
        let gpu = Arc::new(Self {
            device,
            context: context.ok_or("no D3D11 context")?,
            luid,
        });
        gpus.push(Arc::downgrade(&gpu));
        Ok(gpu)
    }

    /// Whether the driver crashed or was updated, after which the device is of no use.
    pub(crate) fn is_lost(&self) -> bool {
        unsafe { self.device.GetDeviceRemovedReason() }.is_err()
    }

    fn texture(
        &self,
        (width, height): (u32, u32),
        format: DXGI_FORMAT,
        change: impl FnOnce(&mut D3D11_TEXTURE2D_DESC),
    ) -> Result<ID3D11Texture2D, String> {
        let mut desc = D3D11_TEXTURE2D_DESC {
            Width: width,
            Height: height,
            MipLevels: 1,
            ArraySize: 1,
            Format: format,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: D3D11_BIND_RENDER_TARGET.0 as u32,
            ..Default::default()
        };
        change(&mut desc);
        let mut texture = None;
        unsafe { self.device.CreateTexture2D(&desc, None, Some(&mut texture)) }
            .context("CreateTexture2D")?;
        texture.ok_or("no texture".into())
    }
}

/// An NV12 picture in the memory of a GPU, with the colours of
/// [`bgra_to_nv12`](crate::hw_encoder::bgra_to_nv12). Its texture is used again after the last
/// clone.
#[derive(Clone)]
pub struct GpuPicture {
    pub(crate) texture: ID3D11Texture2D,
    pub(crate) gpu: Arc<Gpu>,
}

// SAFETY: textures are free-threaded, and only change through the context, which is protected.
unsafe impl Send for GpuPicture {}
unsafe impl Sync for GpuPicture {}

impl PartialEq for GpuPicture {
    fn eq(&self, other: &Self) -> bool {
        self.texture == other.texture
    }
}

impl Eq for GpuPicture {}

impl fmt::Debug for GpuPicture {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        let (width, height) = self.size();
        write!(f, "GpuPicture({width}x{height})")
    }
}

impl GpuPicture {
    /// Both sides are even.
    pub fn size(&self) -> (u32, u32) {
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        unsafe { self.texture.GetDesc(&mut desc) };
        (desc.Width, desc.Height)
    }

    /// Copies the picture to `out`, laid out as by `bgra_to_nv12`. Slow, because it waits for the
    /// GPU: only for encoders that can't take the picture itself.
    pub(crate) fn read(&self, out: &mut [u8]) -> Result<(), String> {
        let size = self.size();
        let (width, height) = (size.0 as usize, size.1 as usize);
        if out.len() != width * height * 3 / 2 {
            return Err("no room for the picture".into());
        }
        let staging = self.gpu.texture(size, DXGI_FORMAT_NV12, |desc| {
            desc.Usage = D3D11_USAGE_STAGING;
            desc.BindFlags = 0;
            desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ.0 as u32;
        })?;
        let context = &self.gpu.context;
        let mut map = D3D11_MAPPED_SUBRESOURCE::default();
        unsafe {
            context.CopyResource(&staging, &self.texture);
            context
                .Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut map))
                .context("Map")?;
            for (row, to) in out.chunks_exact_mut(width).enumerate() {
                let from = map.pData.cast::<u8>().add(row * map.RowPitch as usize);
                // SAFETY: while mapped, the rows of UV follow those of Y.
                to.copy_from_slice(std::slice::from_raw_parts(from, width));
            }
            context.Unmap(&staging, 0);
        }
        Ok(())
    }
}

/// Copies a BGRA texture to others, converted and turned.
struct Blit {
    video: ID3D11VideoDevice,
    context: ID3D11VideoContext,
    kinds: ID3D11VideoProcessorEnumerator,
    processor: ID3D11VideoProcessor,
    from: ID3D11VideoProcessorInputView,
}

impl Blit {
    /// Turns clockwise by `turns` quarters. Takes the top left `shown` pixels, and scales them to
    /// `size` if that is not what they have once turned.
    fn new(
        gpu: &Gpu,
        from: &ID3D11Texture2D,
        (width, height): (u32, u32),
        turns: usize,
        size: (u32, u32),
    ) -> Result<Self, String> {
        let video: ID3D11VideoDevice = gpu.device.cast().context("ID3D11VideoDevice")?;
        let context: ID3D11VideoContext = gpu.context.cast().context("ID3D11VideoContext")?;
        let rate = DXGI_RATIONAL {
            Numerator: 60,
            Denominator: 1,
        };
        let content = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
            InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
            InputFrameRate: rate,
            InputWidth: width,
            InputHeight: height,
            OutputFrameRate: rate,
            OutputWidth: size.0,
            OutputHeight: size.1,
            Usage: D3D11_VIDEO_USAGE_OPTIMAL_SPEED,
        };
        unsafe {
            let kinds = video
                .CreateVideoProcessorEnumerator(&content)
                .context("CreateVideoProcessorEnumerator")?;
            let mut can = D3D11_VIDEO_PROCESSOR_CAPS::default();
            kinds
                .GetVideoProcessorCaps(&mut can)
                .context("GetVideoProcessorCaps")?;
            if turns != 0
                && can.FeatureCaps & D3D11_VIDEO_PROCESSOR_FEATURE_CAPS_ROTATION.0 as u32 == 0
            {
                return Err("the GPU can't turn pictures".into());
            }
            let processor = video
                .CreateVideoProcessor(&kinds, 0)
                .context("CreateVideoProcessor")?;
            let desc = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
                ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
                ..Default::default()
            };
            let mut view = None;
            video
                .CreateVideoProcessorInputView(from, &kinds, &desc, Some(&mut view))
                .context("CreateVideoProcessorInputView")?;

            // The defaults are full-range RGB and BT.601. These bits are the nominal range, of
            // which 1 is 16 to 235; RGB ignores it.
            let limited = D3D11_VIDEO_PROCESSOR_COLOR_SPACE { _bitfield: 1 << 4 };
            context.VideoProcessorSetOutputColorSpace(&processor, &limited);
            context.VideoProcessorSetStreamColorSpace(&processor, 0, &Default::default());
            // Or drivers may sharpen and brighten it as they do films.
            context.VideoProcessorSetStreamAutoProcessingMode(&processor, 0, false);
            let shown = RECT {
                left: 0,
                top: 0,
                right: width as i32,
                bottom: height as i32,
            };
            context.VideoProcessorSetStreamSourceRect(&processor, 0, true, Some(&shown));
            context.VideoProcessorSetStreamRotation(
                &processor,
                0,
                turns != 0,
                D3D11_VIDEO_PROCESSOR_ROTATION(turns as i32),
            );
            Ok(Self {
                video,
                context,
                kinds,
                processor,
                from: view.ok_or("no input view")?,
            })
        }
    }

    /// Lets `run` write to a texture.
    fn target(&self, to: &ID3D11Texture2D) -> Result<ID3D11VideoProcessorOutputView, String> {
        let desc = D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
            ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
            ..Default::default()
        };
        let mut view = None;
        unsafe {
            self.video
                .CreateVideoProcessorOutputView(to, &self.kinds, &desc, Some(&mut view))
        }
        .context("CreateVideoProcessorOutputView")?;
        view.ok_or("no output view".into())
    }

    fn run(&self, to: &ID3D11VideoProcessorOutputView) -> Result<(), String> {
        let mut stream = D3D11_VIDEO_PROCESSOR_STREAM {
            Enable: true.into(),
            pInputSurface: ManuallyDrop::new(Some(self.from.clone())),
            ..Default::default()
        };
        let done = unsafe {
            self.context
                .VideoProcessorBlt(&self.processor, to, 0, std::slice::from_ref(&stream))
        };
        // SAFETY: not used again.
        unsafe { ManuallyDrop::drop(&mut stream.pInputSurface) };
        done.context("VideoProcessorBlt")
    }
}

/// A texture for pictures, which is free while it has no more than `unused` references.
struct Slot {
    texture: ID3D11Texture2D,
    target: ID3D11VideoProcessorOutputView,
    unused: u32,
}

/// What one display shows, from which it makes pictures.
///
/// The GPU does things in the order they were asked for, so only the finished pictures, which
/// others hold on to, need more than one texture.
pub(crate) struct Screen {
    gpu: Arc<Gpu>,
    size: (u32, u32),
    /// The size of its pictures. Both sides are even.
    picture_size: (u32, u32),
    /// Where images land before they are turned, on displays that need it.
    turn: Option<(ID3D11Texture2D, Blit, ID3D11VideoProcessorOutputView)>,
    /// The display without a cursor.
    clean: ID3D11Texture2D,
    seen: bool,
    /// What becomes the picture.
    composed: ID3D11Texture2D,
    convert: Blit,
    slots: Vec<Slot>,
    /// Where GDI draws the cursor, and its size.
    scratch: Option<(IDXGISurface1, (i32, i32))>,
}

impl Screen {
    /// For images of `size`, which the display shows turned clockwise by `turns` quarters. Pictures
    /// are upright and scaled to `picture_size`.
    pub(crate) fn new(
        gpu: Arc<Gpu>,
        size: (u32, u32),
        turns: usize,
        picture_size: (u32, u32),
    ) -> Result<Self, String> {
        let bgra = |size| gpu.texture(size, DXGI_FORMAT_B8G8R8A8_UNORM, |_| {});
        let shown = if turns % 2 == 0 {
            size
        } else {
            (size.1, size.0)
        };
        let clean = bgra(shown)?;
        let composed = bgra(shown)?;
        let turn = if turns == 0 {
            None
        } else {
            let landing = bgra(size)?;
            let blit = Blit::new(&gpu, &landing, size, turns, shown)?;
            let target = blit.target(&clean)?;
            Some((landing, blit, target))
        };
        // An odd last row or column is left out.
        let even = |(width, height): (u32, u32)| (width & !1, height & !1);
        let picture_size = even(picture_size);
        let convert = Blit::new(&gpu, &composed, even(shown), 0, picture_size)?;
        Ok(Self {
            gpu,
            size: shown,
            picture_size,
            turn,
            clean,
            seen: false,
            composed,
            convert,
            slots: Vec::new(),
            scratch: None,
        })
    }

    /// Width and height as the display shows them.
    pub(crate) fn size(&self) -> (usize, usize) {
        (self.size.0 as usize, self.size.1 as usize)
    }

    pub(crate) fn picture_size(&self) -> (u32, u32) {
        self.picture_size
    }

    pub(crate) fn is_lost(&self) -> bool {
        self.gpu.is_lost()
    }

    /// Takes over an image from Desktop Duplication, which may be released right after.
    pub(crate) fn load(&mut self, image: &ID3D11Texture2D) -> Result<(), String> {
        let landing = self.turn.as_ref().map_or(&self.clean, |t| &t.0);
        unsafe { self.gpu.context.CopyResource(landing, image) };
        if let Some((_, blit, target)) = &self.turn {
            blit.run(target)?;
        }
        self.seen = true;
        Ok(())
    }

    /// Takes over a whole picture of the display, in BGRA rows without padding.
    pub(crate) fn upload(&mut self, bgra: &[u8]) {
        let row = self.size.0 * 4;
        assert_eq!(bgra.len(), row as usize * self.size.1 as usize);
        unsafe {
            self.gpu
                .context
                .UpdateSubresource(&self.clean, 0, None, bgra.as_ptr().cast(), row, 0)
        };
        self.seen = true;
    }

    /// The display as it was last seen, with a cursor whose hotspot is at the given place.
    /// `None` if it was never seen.
    pub(crate) fn picture(
        &mut self,
        cursor: Option<(HCURSOR, (i32, i32))>,
    ) -> Result<Option<GpuPicture>, String> {
        if !self.seen {
            return Ok(None);
        }
        unsafe { self.gpu.context.CopyResource(&self.composed, &self.clean) };
        if let Some((shape, at)) = cursor {
            self.draw_cursor(shape, at)?;
        }
        let free = |slot: &&Slot| references(&slot.texture) <= slot.unused;
        let texture = if let Some(slot) = self.slots.iter().find(free) {
            self.convert.run(&slot.target)?;
            slot.texture.clone()
        } else {
            let size = self.picture_size;
            let texture = self.gpu.texture(size, DXGI_FORMAT_NV12, |_| {})?;
            let target = self.convert.target(&texture)?;
            self.convert.run(&target)?;
            if self.slots.len() < PICTURES {
                self.slots.push(Slot {
                    texture: texture.clone(),
                    target,
                    // Without the one that is returned.
                    unused: references(&texture) - 1,
                });
            }
            texture
        };
        // Starts now, instead of when the encoder needs it.
        unsafe { self.gpu.context.Flush() };
        Ok(Some(GpuPicture {
            texture,
            gpu: self.gpu.clone(),
        }))
    }

    /// GDI draws on a copy of what is below the cursor, so shapes that invert the screen, such as
    /// the text cursor, look as they do on the machine itself.
    fn draw_cursor(&mut self, shape: HCURSOR, at: (i32, i32)) -> Result<(), String> {
        // Programs may destroy their cursor at any time.
        let Ok(((w, h), hotspot)) = measure(shape) else {
            return Ok(());
        };
        let (left, top) = (at.0 - hotspot.0, at.1 - hotspot.1);
        let columns = inside(left, w, self.size.0 as i32);
        let rows = inside(top, h, self.size.1 as i32);
        if columns.is_empty() || rows.is_empty() {
            return Ok(());
        }
        let surface = match &self.scratch {
            Some((surface, size)) if *size == (w, h) => surface,
            _ => {
                let size = (w as u32, h as u32);
                let new = self
                    .gpu
                    .texture(size, DXGI_FORMAT_B8G8R8A8_UNORM, |desc| {
                        desc.MiscFlags = D3D11_RESOURCE_MISC_GDI_COMPATIBLE.0 as u32;
                    })?
                    .cast()
                    .context("IDXGISurface1")?;
                &self.scratch.insert((new, (w, h))).0
            }
        };
        let scratch: ID3D11Texture2D = surface.cast().context("ID3D11Texture2D")?;
        let context = &self.gpu.context;
        // The part of the cursor that is on the display, moved by an offset.
        let part = |x: i32, y: i32| D3D11_BOX {
            left: (x + columns.start) as u32,
            top: (y + rows.start) as u32,
            front: 0,
            right: (x + columns.end) as u32,
            bottom: (y + rows.end) as u32,
            back: 1,
        };
        let (small, big) = (part(0, 0), part(left, top));
        unsafe {
            context.CopySubresourceRegion(
                &scratch,
                0,
                small.left,
                small.top,
                0,
                &self.composed,
                0,
                Some(&big),
            );
            let dc = surface.GetDC(false).context("GetDC")?;
            let drawn = DrawIconEx(dc, 0, 0, HICON(shape.0), w, h, 0, None, DI_NORMAL);
            surface.ReleaseDC(None).context("ReleaseDC")?;
            if let Err(e) = drawn {
                log::debug!("cannot draw the cursor: {e}");
                return Ok(());
            }
            context.CopySubresourceRegion(
                &self.composed,
                0,
                big.left,
                big.top,
                0,
                &scratch,
                0,
                Some(&small),
            );
        }
        Ok(())
    }
}

#[cfg(test)]
impl Screen {
    /// A texture such as Desktop Duplication gives.
    pub(crate) fn texture_of(&self, bgra: &[u8], size: (u32, u32)) -> ID3D11Texture2D {
        let texture = self
            .gpu
            .texture(size, DXGI_FORMAT_B8G8R8A8_UNORM, |_| {})
            .unwrap();
        let from = bgra.as_ptr().cast();
        unsafe {
            self.gpu
                .context
                .UpdateSubresource(&texture, 0, None, from, size.0 * 4, 0)
        };
        texture
    }
}

#[cfg(test)]
mod tests {
    use windows::Win32::Foundation::ERROR_NOT_ALL_ASSIGNED;
    use windows::Win32::Security::{SE_CHANGE_NOTIFY_NAME, SE_CREATE_TOKEN_NAME};

    use super::*;

    #[test]
    fn a_privilege_that_is_not_held_is_an_error() {
        // Everyone holds the first, and only Windows itself the second.
        assert_eq!(enable_privilege(SE_CHANGE_NOTIFY_NAME), Ok(()));
        assert_eq!(
            enable_privilege(SE_CREATE_TOKEN_NAME),
            Err(ERROR_NOT_ALL_ASSIGNED.into())
        );
    }
}
