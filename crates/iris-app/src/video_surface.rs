//! Video pictures in the form that each platform paints fastest.

use std::sync::Arc;

use gpui::{App, Bounds, Corners, Pixels, RenderImage, Window};

#[derive(Clone)]
pub enum VideoFrameSurface {
    /// Uploaded to the GPU when it is first painted.
    Image(Arc<RenderImage>),
    /// Already on the GPU, where Metal reads it in place.
    #[cfg(target_os = "macos")]
    Metal(iris_decode::RetainedCvPixelBuffer),
}

impl VideoFrameSurface {
    /// `bgra` has no row padding.
    pub fn from_bgra(width: u32, height: u32, bgra: Vec<u8>) -> Result<Self, String> {
        let pixels = image::RgbaImage::from_raw(width, height, bgra)
            .ok_or("The video decoder returned a picture of the wrong size")?;
        // GPUI reads these pixels as BGRA.
        let image = RenderImage::new(vec![image::Frame::new(pixels)]);
        Ok(Self::Image(Arc::new(image)))
    }

    /// A copy of the pixels, for saving.
    pub fn to_rgba(&self) -> Result<image::RgbaImage, String> {
        let (width, height) = self.size();
        let mut pixels = match self {
            Self::Image(image) => image.as_bytes(0).unwrap_or_default().to_vec(),
            #[cfg(target_os = "macos")]
            Self::Metal(buffer) => buffer.to_packed_bgra().map_err(|e| e.to_string())?,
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
        }
    }

    /// Frees what GPUI keeps of the picture. `window` is the one being updated, if any.
    pub fn drop_in(self, window: Option<&mut Window>, cx: &mut App) {
        match self {
            Self::Image(image) => cx.drop_image(image, window),
            // GPUI keeps nothing of it after the frames that show it.
            #[cfg(target_os = "macos")]
            Self::Metal(_) => {}
        }
    }
}
