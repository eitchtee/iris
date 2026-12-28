//! Pictures that stay on the GPU, in textures that other Direct3D devices can open.

use std::fmt;
use std::mem::ManuallyDrop;
use std::sync::Arc;

use windows::core::Interface;
use windows::Win32::Foundation::{RECT, S_OK};
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_RATIONAL, DXGI_SAMPLE_DESC,
};
use windows::Win32::Graphics::Dxgi::{IDXGIKeyedMutex, IDXGIResource};

use crate::video::DecodeError;
use crate::win_mf::{Context, OutputLayout};

/// Longer than any GPU takes to draw a picture.
const TIMEOUT_MS: u32 = 100;

/// An opaque BGRA picture on the GPU. Its texture is used again after the last clone.
#[derive(Clone)]
pub struct SharedPicture(Arc<Texture>);

struct Texture {
    texture: ID3D11Texture2D,
    /// Free while it is released with 0.
    mutex: IDXGIKeyedMutex,
    target: ID3D11VideoProcessorOutputView,
    handle: isize,
    size: (u32, u32),
}

// SAFETY: textures are free-threaded, and the decoder's device has its context protected.
unsafe impl Send for Texture {}
unsafe impl Sync for Texture {}

impl fmt::Debug for SharedPicture {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        let (width, height) = self.0.size;
        write!(f, "SharedPicture({width}x{height})")
    }
}

impl SharedPicture {
    /// For `ID3D11Device::OpenSharedResource`, as long as this picture lives. The texture has a keyed
    /// mutex, whose key is always 0.
    pub fn handle(&self) -> isize {
        self.0.handle
    }

    /// Width and height in pixels.
    pub fn size(&self) -> (u32, u32) {
        self.0.size
    }

    /// Copies the pixels to main memory, without row padding. Slow, because it waits for the GPU.
    pub fn to_packed_bgra(&self) -> Result<Vec<u8>, DecodeError> {
        let (width, height) = self.0.size;
        let row = width as usize * 4;
        let mut out = Vec::with_capacity(row * height as usize);
        unsafe {
            let device = self.0.texture.GetDevice().context("reading a GPU")?;
            let context = device.GetImmediateContext().context("reading a GPU")?;
            let staging = texture(&device, self.0.size, |desc| {
                desc.Usage = D3D11_USAGE_STAGING;
                desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ.0 as u32;
            })?;
            self.0
                .while_locked(|| context.CopyResource(&staging, &self.0.texture))?;
            let mut map = D3D11_MAPPED_SUBRESOURCE::default();
            context
                .Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut map))
                .context("mapping a picture")?;
            for y in 0..height as usize {
                let from = map.pData.cast::<u8>().add(y * map.RowPitch as usize);
                // SAFETY: mapped, and each row has at least this many bytes.
                out.extend_from_slice(std::slice::from_raw_parts(from, row));
            }
            context.Unmap(&staging, 0);
        }
        Ok(out)
    }
}

impl Texture {
    fn while_locked<T>(&self, run: impl FnOnce() -> T) -> Result<T, DecodeError> {
        // Not the safe wrapper, which takes a timeout for success.
        let acquired = unsafe {
            (Interface::vtable(&self.mutex).AcquireSync)(self.mutex.as_raw(), 0, TIMEOUT_MS)
        };
        if acquired != S_OK {
            return Err(DecodeError::Platform {
                operation: "waiting for a shared picture",
                status: acquired.0,
            });
        }
        let result = run();
        unsafe { self.mutex.ReleaseSync(0) }.context("releasing a shared picture")?;
        Ok(result)
    }
}

unsafe fn texture(
    device: &ID3D11Device,
    (width, height): (u32, u32),
    change: impl FnOnce(&mut D3D11_TEXTURE2D_DESC),
) -> Result<ID3D11Texture2D, DecodeError> {
    let mut desc = D3D11_TEXTURE2D_DESC {
        Width: width,
        Height: height,
        MipLevels: 1,
        ArraySize: 1,
        Format: DXGI_FORMAT_B8G8R8A8_UNORM,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        ..Default::default()
    };
    change(&mut desc);
    let mut texture = None;
    device
        .CreateTexture2D(&desc, None, Some(&mut texture))
        .context("creating a texture")?;
    texture.ok_or(DecodeError::InvalidData("no texture"))
}

/// Crops the decoder's NV12 pictures and converts them to BGRA, all on the GPU.
pub(crate) struct Converter {
    device: ID3D11Device,
    video: ID3D11VideoDevice,
    context: ID3D11VideoContext,
    kinds: ID3D11VideoProcessorEnumerator,
    processor: ID3D11VideoProcessor,
    layout: OutputLayout,
    pool: Vec<SharedPicture>,
}

impl Converter {
    pub(crate) fn new(device: ID3D11Device, layout: OutputLayout) -> Result<Self, DecodeError> {
        let rate = DXGI_RATIONAL {
            Numerator: 60,
            Denominator: 1,
        };
        let (width, height) = (layout.width as u32, layout.height as u32);
        let content = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
            InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
            InputFrameRate: rate,
            InputWidth: width,
            InputHeight: height,
            OutputFrameRate: rate,
            OutputWidth: width,
            OutputHeight: height,
            Usage: D3D11_VIDEO_USAGE_OPTIMAL_SPEED,
        };
        unsafe {
            let video: ID3D11VideoDevice = device.cast().context("ID3D11VideoDevice")?;
            let context: ID3D11VideoContext = device
                .GetImmediateContext()
                .and_then(|context| context.cast())
                .context("ID3D11VideoContext")?;
            let kinds = video
                .CreateVideoProcessorEnumerator(&content)
                .context("CreateVideoProcessorEnumerator")?;
            let processor = video
                .CreateVideoProcessor(&kinds, 0)
                .context("CreateVideoProcessor")?;
            // The defaults are BT.601 and full-range RGB. These bits are the nominal range, of which 1
            // is 16 to 235.
            let limited = D3D11_VIDEO_PROCESSOR_COLOR_SPACE { _bitfield: 1 << 4 };
            context.VideoProcessorSetStreamColorSpace(&processor, 0, &limited);
            context.VideoProcessorSetOutputColorSpace(&processor, &Default::default());
            // Or drivers may sharpen and brighten it as they do films.
            context.VideoProcessorSetStreamAutoProcessingMode(&processor, 0, false);
            let visible = RECT {
                left: layout.x as i32,
                top: layout.y as i32,
                right: (layout.x + layout.width) as i32,
                bottom: (layout.y + layout.height) as i32,
            };
            context.VideoProcessorSetStreamSourceRect(&processor, 0, true, Some(&visible));
            Ok(Self {
                device,
                video,
                context,
                kinds,
                processor,
                layout,
                pool: Vec::new(),
            })
        }
    }

    pub(crate) fn fits(&self, device: &ID3D11Device, layout: &OutputLayout) -> bool {
        self.device == *device && self.layout == *layout
    }

    /// Converts the picture at `index` of the decoder's textures. Doesn't wait for the GPU.
    pub(crate) fn convert(
        &mut self,
        from: &ID3D11Texture2D,
        index: u32,
    ) -> Result<SharedPicture, DecodeError> {
        let free = self.pool.iter().find(|p| Arc::strong_count(&p.0) == 1);
        let picture = match free {
            Some(free) => free.clone(),
            None => {
                let new = self.picture()?;
                self.pool.push(new.clone());
                new
            }
        };
        let desc = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
            ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
            Anonymous: D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0 {
                Texture2D: D3D11_TEX2D_VPIV {
                    MipSlice: 0,
                    ArraySlice: index,
                },
            },
            ..Default::default()
        };
        let mut view = None;
        unsafe {
            self.video
                .CreateVideoProcessorInputView(from, &self.kinds, &desc, Some(&mut view))
                .context("CreateVideoProcessorInputView")?;
            let mut stream = D3D11_VIDEO_PROCESSOR_STREAM {
                Enable: true.into(),
                pInputSurface: ManuallyDrop::new(view),
                ..Default::default()
            };
            let done = picture.0.while_locked(|| {
                self.context.VideoProcessorBlt(
                    &self.processor,
                    &picture.0.target,
                    0,
                    std::slice::from_ref(&stream),
                )
            });
            // SAFETY: not used again.
            ManuallyDrop::drop(&mut stream.pInputSurface);
            done?.context("VideoProcessorBlt")?;
        }
        Ok(picture)
    }

    fn picture(&self) -> Result<SharedPicture, DecodeError> {
        let size = (self.layout.width as u32, self.layout.height as u32);
        unsafe {
            let texture = texture(&self.device, size, |desc| {
                desc.BindFlags = (D3D11_BIND_RENDER_TARGET | D3D11_BIND_SHADER_RESOURCE).0 as u32;
                desc.MiscFlags = D3D11_RESOURCE_MISC_SHARED_KEYEDMUTEX.0 as u32;
            })?;
            let desc = D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
                ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
                ..Default::default()
            };
            let mut target = None;
            self.video
                .CreateVideoProcessorOutputView(&texture, &self.kinds, &desc, Some(&mut target))
                .context("CreateVideoProcessorOutputView")?;
            let handle = texture
                .cast::<IDXGIResource>()
                .and_then(|resource| resource.GetSharedHandle())
                .context("sharing a texture")?;
            Ok(SharedPicture(Arc::new(Texture {
                mutex: texture.cast().context("IDXGIKeyedMutex")?,
                target: target.ok_or(DecodeError::InvalidData("no output view"))?,
                handle: handle.0 as isize,
                texture,
                size,
            })))
        }
    }
}
