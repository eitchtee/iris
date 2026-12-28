//! Video pictures in the form that each platform paints fastest.

#[cfg(windows)]
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::Arc;

use gpui::{App, Bounds, Corners, Pixels, RenderImage, Window};

#[derive(Clone)]
pub enum VideoFrameSurface {
    /// Uploaded to the GPU when it is first painted.
    Image(Arc<RenderImage>),
    /// Already on the GPU, where Metal reads it in place.
    #[cfg(target_os = "macos")]
    Metal(iris_decode::RetainedCvPixelBuffer),
    /// Already on the GPU, where GPUI's renderer copies it from.
    #[cfg(windows)]
    Shared(Arc<SharedImage>),
}

#[cfg(windows)]
pub struct SharedImage {
    /// Stands in for the picture in GPUI. Nobody reads its pixels, so they never take up memory.
    image: Arc<RenderImage>,
    picture: iris_decode::SharedPicture,
}

#[cfg(windows)]
impl Drop for SharedImage {
    fn drop(&mut self) {
        gpui_renderer_d3d11::unshare_image(self.image.id);
    }
}

/// Set once GPUI's renderer could not open a picture, such as after it moved to another GPU.
#[cfg(windows)]
static CANNOT_SHARE: AtomicBool = AtomicBool::new(false);

impl VideoFrameSurface {
    /// `bgra` has no row padding.
    pub fn from_bgra(width: u32, height: u32, bgra: Vec<u8>) -> Result<Self, String> {
        render_image(width, height, bgra).map(Self::Image)
    }

    #[cfg(windows)]
    pub fn from_shared(picture: iris_decode::SharedPicture) -> Result<Self, String> {
        let (width, height) = picture.size();
        if CANNOT_SHARE.load(Relaxed) {
            let bgra = picture.to_packed_bgra().map_err(|e| e.to_string())?;
            return Self::from_bgra(width, height, bgra);
        }
        let image = render_image(width, height, vec![0; width as usize * height as usize * 4])?;
        gpui_renderer_d3d11::share_image(image.id, picture.handle());
        Ok(Self::Shared(Arc::new(SharedImage { image, picture })))
    }

    /// A copy of the pixels, for saving.
    pub fn to_rgba(&self) -> Result<image::RgbaImage, String> {
        let (width, height) = self.size();
        let mut pixels = match self {
            Self::Image(image) => image.as_bytes(0).unwrap_or_default().to_vec(),
            #[cfg(target_os = "macos")]
            Self::Metal(buffer) => buffer.to_packed_bgra().map_err(|e| e.to_string())?,
            #[cfg(windows)]
            Self::Shared(shared) => shared.picture.to_packed_bgra().map_err(|e| e.to_string())?,
        };
        for pixel in pixels.as_chunks_mut::<4>().0 {
            pixel.swap(0, 2);
        }
        image::RgbaImage::from_raw(width, height, pixels)
            .ok_or_else(|| "The picture has the wrong size".into())
    }

    /// Width and height in pixels.
    pub fn size(&self) -> (u32, u32) {
        match self {
            Self::Image(image) => {
                let size = image.size(0);
                (size.width.into(), size.height.into())
            }
            #[cfg(target_os = "macos")]
            Self::Metal(buffer) => (buffer.width() as u32, buffer.height() as u32),
            #[cfg(windows)]
            Self::Shared(shared) => shared.picture.size(),
        }
    }

    /// Fills `target`. Only for the paint phase of an element.
    pub fn paint(&self, target: Bounds<Pixels>, window: &mut Window) {
        match self {
            Self::Image(image) => {
                // Fails only for a picture larger than the GPU accepts; the area stays as it was.
                let _ =
                    window.paint_image(target, target, Corners::default(), image.clone(), 0, false);
            }
            #[cfg(target_os = "macos")]
            Self::Metal(buffer) => window.paint_surface(target, buffer.pixel_buffer()),
            #[cfg(windows)]
            Self::Shared(shared) => {
                let image = shared.image.clone();
                let painted =
                    window.paint_image(target, target, Corners::default(), image, 0, false);
                if painted.is_err() {
                    CANNOT_SHARE.store(true, Relaxed);
                    // This picture may be the last one for long.
                    if let Ok(copy) = Self::from_shared(shared.picture.clone()) {
                        copy.paint(target, window);
                    }
                }
            }
        }
    }

    /// Frees what GPUI keeps of the picture. `window` is the one being updated, if any.
    pub fn drop_in(self, window: Option<&mut Window>, cx: &mut App) {
        match self {
            Self::Image(image) => cx.drop_image(image, window),
            // GPUI keeps nothing of it after the frames that show it.
            #[cfg(target_os = "macos")]
            Self::Metal(_) => {}
            #[cfg(windows)]
            Self::Shared(shared) => cx.drop_image(shared.image.clone(), window),
        }
    }
}

fn render_image(width: u32, height: u32, bgra: Vec<u8>) -> Result<Arc<RenderImage>, String> {
    let pixels = image::RgbaImage::from_raw(width, height, bgra)
        .ok_or("The video decoder returned a picture of the wrong size")?;
    // GPUI reads these pixels as BGRA.
    Ok(Arc::new(RenderImage::new(vec![image::Frame::new(pixels)])))
}
