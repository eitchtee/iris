//! Images that another Direct3D device in this process has drawn already. Not in GPUI itself.

use anyhow::{Context, Result, ensure};
use gpui::ImageId;
use parking_lot::Mutex;
use windows::{
    Win32::{
        Foundation::{HANDLE, S_OK},
        Graphics::{
            Direct3D11::{ID3D11Device, ID3D11Texture2D},
            Dxgi::IDXGIKeyedMutex,
        },
    },
    core::Interface,
};

/// Longer than any GPU takes to draw a picture.
const TIMEOUT_MS: u32 = 100;

static SHARED: Mutex<Vec<(ImageId, isize)>> = Mutex::new(Vec::new());

/// Has renderers copy the image `id` from a texture instead of uploading its bytes, until
/// [`unshare_image`].
///
/// `handle` is from `IDXGIResource::GetSharedHandle`, for a BGRA texture as large as the image, on
/// the same GPU, with a keyed mutex that is released with 0. Painting the image fails if it is not.
pub fn share_image(id: ImageId, handle: isize) {
    SHARED.lock().push((id, handle));
}

pub fn unshare_image(id: ImageId) {
    SHARED.lock().retain(|(shared, _)| *shared != id);
}

pub(crate) fn shared_handle(id: ImageId) -> Option<isize> {
    let shared = SHARED.lock();
    shared.iter().find(|(s, _)| *s == id).map(|(_, h)| *h)
}

/// Runs `copy` with the texture while nothing else uses it.
pub(crate) fn with_shared_texture(
    device: &ID3D11Device,
    handle: isize,
    copy: impl FnOnce(&ID3D11Texture2D),
) -> Result<()> {
    let mut texture: Option<ID3D11Texture2D> = None;
    unsafe { device.OpenSharedResource(HANDLE(handle as _), &mut texture) }
        .context("opening a shared image")?;
    let texture = texture.context("no shared image")?;
    let mutex: IDXGIKeyedMutex = texture.cast()?;
    // Not the safe wrapper, which takes a timeout for success.
    let acquired = unsafe { (Interface::vtable(&mutex).AcquireSync)(mutex.as_raw(), 0, TIMEOUT_MS) };
    ensure!(acquired == S_OK, "a shared image stays in use: {acquired:?}");
    copy(&texture);
    unsafe { mutex.ReleaseSync(0) }.context("releasing a shared image")
}
