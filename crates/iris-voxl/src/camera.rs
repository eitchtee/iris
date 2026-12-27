//! The webcams of this computer, as JPEG pictures.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use bytes::Bytes;
use iris_proto::protocol::CameraInfo;
use parking_lot::Mutex;

/// Between two pictures.
const FRAME_TIME: Duration = Duration::from_nanos(1_000_000_000 / 15);
#[cfg(any(windows, target_os = "macos"))]
const QUALITY: u8 = 75;

type OnFrame = Box<dyn FnMut(Bytes) + Send>;
/// Everyone who watches one camera. Empty once it has stopped.
type Viewers = Arc<Mutex<Vec<(u64, OnFrame)>>>;

struct Open {
    viewers: Viewers,
    _device: platform::Device,
}

/// Cameras that are running, because Windows opens each of them only once.
static OPEN: Mutex<BTreeMap<String, Open>> = Mutex::new(BTreeMap::new());

/// The cameras of this computer, without turning them on.
pub fn list_cameras() -> Result<Vec<CameraInfo>, String> {
    platform::list()
}

/// Watches one camera until it is dropped. The camera turns off with its last viewer.
pub struct CameraCapturer {
    id: String,
    viewer: u64,
    viewers: Viewers,
}

impl CameraCapturer {
    /// Turns the camera on, which can take a second. Its pictures have at most `max` pixels in each
    /// direction, unless somebody else watches it already. `on_frame` must not block, and is dropped if
    /// the camera stops by itself.
    pub fn open(
        id: &str,
        max: (u32, u32),
        on_frame: impl FnMut(Bytes) + Send + 'static,
    ) -> Result<Self, String> {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let viewer = NEXT.fetch_add(1, Ordering::Relaxed);
        let on_frame: OnFrame = Box::new(on_frame);
        let mut open = OPEN.lock();
        if let Some(camera) = open.get(id) {
            let mut viewers = camera.viewers.lock();
            if !viewers.is_empty() {
                viewers.push((viewer, on_frame));
                drop(viewers);
                return Ok(Self {
                    id: id.into(),
                    viewer,
                    viewers: camera.viewers.clone(),
                });
            }
        }
        open.remove(id);
        let viewers: Viewers = Arc::new(Mutex::new(vec![(viewer, on_frame)]));
        let pictures = Pictures {
            viewers: viewers.clone(),
            pace: Pace::default(),
        };
        let device = platform::Device::open(id, max, pictures)?;
        let camera = Open {
            viewers: viewers.clone(),
            _device: device,
        };
        open.insert(id.into(), camera);
        Ok(Self {
            id: id.into(),
            viewer,
            viewers,
        })
    }
}

impl Drop for CameraCapturer {
    fn drop(&mut self) {
        // First, because another camera may be opening for a while.
        self.viewers.lock().retain(|(id, _)| *id != self.viewer);
        let mut open = OPEN.lock();
        // Somebody may watch it again by now.
        if open
            .get(&self.id)
            .is_some_and(|camera| camera.viewers.lock().is_empty())
        {
            open.remove(&self.id);
        }
    }
}

/// Where a camera leaves its pictures. Its viewers are gone when this is dropped.
struct Pictures {
    viewers: Viewers,
    pace: Pace,
}

#[cfg(any(windows, target_os = "macos"))]
impl Pictures {
    /// Whether to show the picture that the camera has just taken.
    fn wanted(&mut self) -> bool {
        self.pace.due(Instant::now())
    }

    fn show(&self, jpeg: Bytes) {
        for (_, on_frame) in self.viewers.lock().iter_mut() {
            on_frame(jpeg.clone());
        }
    }
}

impl Drop for Pictures {
    fn drop(&mut self) {
        self.viewers.lock().clear();
    }
}

/// Leaves out pictures of cameras that take more than are needed.
#[derive(Default)]
struct Pace {
    next: Option<Instant>,
}

impl Pace {
    #[cfg_attr(not(any(windows, target_os = "macos")), allow(dead_code))]
    fn due(&mut self, now: Instant) -> bool {
        match self.next {
            Some(next) if now < next => false,
            // Counted from when it was due, so that the average stays right.
            next => {
                self.next = Some((next.unwrap_or(now) + FRAME_TIME).max(now));
                true
            }
        }
    }
}

#[cfg(any(windows, target_os = "macos"))]
fn jpeg(rgb: &[u8], width: u32, height: u32) -> Result<Bytes, String> {
    let mut out = Vec::new();
    image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, QUALITY)
        .encode(rgb, width, height, image::ExtendedColorType::Rgb8)
        .map_err(|e| format!("cannot compress a picture: {e}"))?;
    Ok(out.into())
}

/// Many cameras leave out the standard Huffman tables, without which not every decoder can read the
/// picture. This adds them, as in ITU T.81, annex K.
#[cfg(any(windows, test))]
fn with_huffman_tables(picture: &[u8]) -> Bytes {
    use std::sync::LazyLock;

    const TABLES: u8 = 0xC4;
    /// The encoder writes the same ones.
    static STANDARD: LazyLock<Vec<u8>> = LazyLock::new(|| {
        let picture = jpeg(&[0; 3], 1, 1).unwrap_or_default();
        let tables = segments(&picture).filter(|(_, segment)| segment[1] == TABLES);
        tables.flat_map(|(_, segment)| segment.to_vec()).collect()
    });
    let mut last = 0;
    for (start, segment) in segments(picture) {
        if segment[1] == TABLES {
            return Bytes::copy_from_slice(picture);
        }
        last = start + segment.len();
    }
    [&picture[..last], &STANDARD, &picture[last..]]
        .concat()
        .into()
}

/// Where each segment before the scan starts, and the segment with its marker.
#[cfg(any(windows, test))]
fn segments(picture: &[u8]) -> impl Iterator<Item = (usize, &[u8])> {
    const SCAN: u8 = 0xDA;
    // After the start of the image.
    let mut at = 2;
    std::iter::from_fn(move || {
        let start = at;
        let header = picture.get(start..start + 4)?;
        if header[0] != 0xFF || header[1] == SCAN {
            return None;
        }
        at += 2 + usize::from(u16::from_be_bytes([header[2], header[3]]));
        Some((start, picture.get(start..at)?))
    })
}

#[cfg(windows)]
mod platform {
    use std::thread;

    use std::sync::atomic::AtomicBool;

    use windows::core::{Interface, GUID, HSTRING, PWSTR};
    use windows::Win32::Media::MediaFoundation::*;
    use windows::Win32::System::Com::CoTaskMemFree;
    use yuv::{yuv_nv12_to_rgb, YuvBiPlanarImage, YuvConversionMode, YuvRange, YuvStandardMatrix};

    use super::*;
    use crate::hw_encoder::MfSession;
    use crate::win::gpu::Context;

    const STREAM: u32 = MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32;
    /// Cameras can round 15 down a little.
    const MIN_FPS: f32 = 14.0;

    /// One of the ways in which a camera can take pictures.
    #[derive(Debug, Clone, Copy, PartialEq)]
    pub(super) struct Format {
        /// Among the types of the camera.
        pub index: u32,
        pub mjpg: bool,
        pub width: u32,
        pub height: u32,
        pub fps: f32,
    }

    /// The largest pictures of up to `max`, and no more of them than needed.
    pub(super) fn choose(formats: &[Format], max: (u32, u32)) -> Option<&Format> {
        formats.iter().max_by(|a, b| {
            let rank = |f: &Format| {
                let area = i64::from(f.width) * i64::from(f.height);
                let fits = f.width <= max.0 && f.height <= max.1;
                let size = if fits { area } else { -area };
                (f.fps >= MIN_FPS, fits, size, f.mjpg)
            };
            // Among those that are fast enough, slower ones leave more of USB to other cameras.
            let fps = if a.fps >= MIN_FPS {
                b.fps.total_cmp(&a.fps)
            } else {
                a.fps.total_cmp(&b.fps)
            };
            rank(a).cmp(&rank(b)).then(fps)
        })
    }

    /// `size` made to fit into `max`, with even sides.
    pub(super) fn fit((width, height): (u32, u32), max: (u32, u32)) -> (u32, u32) {
        let scale = f64::min(
            f64::from(max.0) / f64::from(width),
            f64::from(max.1) / f64::from(height),
        )
        .min(1.0);
        let side = |side: u32| ((f64::from(side) * scale) as u32 & !1).max(2);
        (side(width), side(height))
    }

    fn enumerate() -> Result<Vec<IMFActivate>, String> {
        let (mut list, mut count) = (std::ptr::null_mut(), 0);
        // SAFETY: Windows allocates the list, and each entry is taken out of it once.
        unsafe {
            let wanted = attributes()?;
            MFEnumDeviceSources(&wanted, &mut list, &mut count).context("MFEnumDeviceSources")?;
            if list.is_null() {
                return Ok(Vec::new());
            }
            let found = (0..count as usize).filter_map(|i| list.add(i).read());
            let found = found.collect();
            CoTaskMemFree(Some(list.cast()));
            Ok(found)
        }
    }

    /// Those that stand for cameras.
    fn attributes() -> Result<IMFAttributes, String> {
        let mut attributes = None;
        unsafe {
            MFCreateAttributes(&mut attributes, 2).context("MFCreateAttributes")?;
            let attributes = attributes.ok_or("MFCreateAttributes returned nothing")?;
            attributes
                .SetGUID(
                    &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE,
                    &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_GUID,
                )
                .context("SetGUID")?;
            Ok(attributes)
        }
    }

    fn string(attributes: &IMFActivate, key: &GUID) -> Option<String> {
        let (mut value, mut length) = (PWSTR::null(), 0);
        // SAFETY: Windows allocates the string, which is freed after it is copied.
        unsafe {
            attributes
                .GetAllocatedString(key, &mut value, &mut length)
                .ok()?;
            let copy = String::from_utf16_lossy(value.as_wide());
            CoTaskMemFree(Some(value.0.cast()));
            Some(copy)
        }
    }

    pub fn list() -> Result<Vec<CameraInfo>, String> {
        let _session = MfSession::start()?;
        let cameras = enumerate()?.into_iter().filter_map(|camera| {
            let id = string(
                &camera,
                &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_SYMBOLIC_LINK,
            )?;
            let name = string(&camera, &MF_DEVSOURCE_ATTRIBUTE_FRIENDLY_NAME);
            // Another program may keep it for itself.
            let (width, height) = largest(&camera)
                .inspect_err(|e| log::debug!("camera {id}: {e}"))
                .unwrap_or_default();
            Some(CameraInfo {
                name: name.unwrap_or_else(|| "Camera".into()),
                id,
                width,
                height,
            })
        });
        Ok(cameras.collect())
    }

    fn largest(camera: &IMFActivate) -> Result<(u32, u32), String> {
        unsafe {
            let source: IMFMediaSource = camera.ActivateObject().context("ActivateObject")?;
            let formats = reader(&source).map(|reader| formats(&reader));
            let _ = source.Shutdown();
            let sizes = formats?.into_iter().map(|f| (f.width, f.height));
            Ok(sizes
                .max_by_key(|(width, height)| u64::from(*width) * u64::from(*height))
                .unwrap_or_default())
        }
    }

    unsafe fn reader(source: &IMFMediaSource) -> Result<IMFSourceReaderEx, String> {
        let mut attributes = None;
        MFCreateAttributes(&mut attributes, 1).context("MFCreateAttributes")?;
        let attributes = attributes.ok_or("MFCreateAttributes returned nothing")?;
        // Converts and scales.
        attributes
            .SetUINT32(&MF_SOURCE_READER_ENABLE_ADVANCED_VIDEO_PROCESSING, 1)
            .context("SetUINT32")?;
        MFCreateSourceReaderFromMediaSource(source, &attributes)
            .and_then(|reader| reader.cast())
            .context("MFCreateSourceReaderFromMediaSource")
    }

    /// Two numbers that Media Foundation keeps in one attribute.
    unsafe fn pair(kind: &IMFMediaType, key: &GUID) -> Option<(u32, u32)> {
        let both = kind.GetUINT64(key).ok()?;
        Some(((both >> 32) as u32, both as u32))
    }

    unsafe fn formats(reader: &IMFSourceReaderEx) -> Vec<Format> {
        let kinds = (0..).map_while(|index| {
            let kind = reader.GetNativeMediaType(STREAM, index).ok()?;
            Some((index, kind))
        });
        let formats = kinds.filter_map(|(index, kind)| {
            let subtype = kind.GetGUID(&MF_MT_SUBTYPE).ok()?;
            let raw = [
                MFVideoFormat_YUY2,
                MFVideoFormat_NV12,
                MFVideoFormat_UYVY,
                MFVideoFormat_I420,
                MFVideoFormat_IYUV,
                MFVideoFormat_RGB24,
                MFVideoFormat_RGB32,
            ];
            let mjpg = subtype == MFVideoFormat_MJPG;
            if !mjpg && !raw.contains(&subtype) {
                return None;
            }
            let (width, height) = pair(&kind, &MF_MT_FRAME_SIZE)?;
            let (count, seconds) = pair(&kind, &MF_MT_FRAME_RATE).unwrap_or((30, 1));
            (width > 0 && height > 0).then(|| Format {
                index,
                mjpg,
                width,
                height,
                fps: count as f32 / seconds.max(1) as f32,
            })
        });
        formats.collect()
    }

    /// Media Foundation's objects may be used from any thread.
    struct SendBox<T>(T);
    unsafe impl<T> Send for SendBox<T> {}

    impl<T> SendBox<T> {
        /// Moves all of it into a closure, and not only the field.
        fn into_inner(self) -> T {
            self.0
        }
    }

    pub struct Device {
        source: SendBox<IMFMediaSource>,
        stopped: Arc<AtomicBool>,
        _session: MfSession,
    }

    impl Device {
        pub fn open(id: &str, max: (u32, u32), pictures: Pictures) -> Result<Self, String> {
            let session = MfSession::start()?;
            let source = unsafe {
                let wanted = attributes()?;
                wanted
                    .SetString(
                        &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_SYMBOLIC_LINK,
                        &HSTRING::from(id),
                    )
                    .context("SetString")?;
                MFCreateDeviceSource(&wanted).context("MFCreateDeviceSource")?
            };
            // Turns the camera off if anything below fails.
            let device = Self {
                source: SendBox(source),
                stopped: Arc::default(),
                _session: session,
            };
            let (reader, mjpg) = unsafe { start(&device.source.0, max)? };
            let reader = SendBox(reader);
            let stopped = device.stopped.clone();
            let name = id.to_owned();
            thread::Builder::new()
                .name("iris-camera".into())
                .spawn(move || {
                    // Not ended by the device, which may be gone before this thread.
                    let session = MfSession::start();
                    let result = unsafe { read(&reader.into_inner(), mjpg, &stopped, pictures) };
                    if let (Err(e), false) = (result, stopped.load(Ordering::Relaxed)) {
                        log::warn!("camera {name} stopped: {e}");
                    }
                    drop(session);
                })
                .map_err(|e| e.to_string())?;
            Ok(device)
        }
    }

    impl Drop for Device {
        fn drop(&mut self) {
            self.stopped.store(true, Ordering::Relaxed);
            // Turns the camera off, and ends a read that is waiting for it.
            let _ = unsafe { self.source.0.Shutdown() };
        }
    }

    /// Returns whether the pictures come as JPEG. Otherwise they are NV12.
    unsafe fn start(
        source: &IMFMediaSource,
        max: (u32, u32),
    ) -> Result<(IMFSourceReaderEx, bool), String> {
        let reader = reader(source)?;
        let formats = formats(&reader);
        let format = choose(&formats, max).ok_or("the camera has no format that can be used")?;
        let native = reader
            .GetNativeMediaType(STREAM, format.index)
            .context("GetNativeMediaType")?;
        let size = fit((format.width, format.height), max);
        let as_is = format.mjpg && size == (format.width, format.height);
        if as_is {
            reader
                .SetCurrentMediaType(STREAM, None, &native)
                .context("SetCurrentMediaType")?;
        } else {
            reader
                .SetNativeMediaType(STREAM, &native)
                .context("SetNativeMediaType")?;
            let wanted = MFCreateMediaType().context("MFCreateMediaType")?;
            let set = || -> windows::core::Result<()> {
                wanted.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
                wanted.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12)?;
                let size = u64::from(size.0) << 32 | u64::from(size.1);
                wanted.SetUINT64(&MF_MT_FRAME_SIZE, size)?;
                reader.SetCurrentMediaType(STREAM, None, &wanted)
            };
            set().context("SetCurrentMediaType")?;
        }
        Ok((reader, as_is))
    }

    unsafe fn read(
        reader: &IMFSourceReaderEx,
        mjpg: bool,
        stopped: &AtomicBool,
        mut pictures: Pictures,
    ) -> Result<(), String> {
        let ended = MF_SOURCE_READERF_ERROR.0 | MF_SOURCE_READERF_ENDOFSTREAM.0;
        while !stopped.load(Ordering::Relaxed) {
            let (mut flags, mut sample) = (0, None);
            reader
                .ReadSample(STREAM, 0, None, Some(&mut flags), None, Some(&mut sample))
                .context("ReadSample")?;
            if flags as i32 & ended != 0 {
                return Err("no more pictures".into());
            }
            let Some(sample) = sample else { continue };
            if !pictures.wanted() {
                continue;
            }
            let buffer = sample
                .ConvertToContiguousBuffer()
                .context("ConvertToContiguousBuffer")?;
            let (mut data, mut length) = (std::ptr::null_mut(), 0);
            buffer
                .Lock(&mut data, None, Some(&mut length))
                .context("Lock")?;
            // SAFETY: the buffer stays locked until the picture is copied out of it.
            let data = std::slice::from_raw_parts(data, length as usize);
            let jpeg = if mjpg {
                Ok(with_huffman_tables(data))
            } else {
                encode(reader, data)
            };
            let _ = buffer.Unlock();
            match jpeg {
                Ok(jpeg) if !jpeg.is_empty() => pictures.show(jpeg),
                Ok(_) => {}
                Err(e) => log::debug!("a picture was lost: {e}"),
            }
        }
        Ok(())
    }

    unsafe fn encode(reader: &IMFSourceReaderEx, nv12: &[u8]) -> Result<Bytes, String> {
        // It can change while the camera runs.
        let kind = reader
            .GetCurrentMediaType(STREAM)
            .context("GetCurrentMediaType")?;
        let (width, height) = pair(&kind, &MF_MT_FRAME_SIZE).ok_or("no picture size")?;
        let (y, uv) = nv12
            .split_at_checked(width as usize * height as usize)
            .ok_or("the picture is too short")?;
        let mut rgb = vec![0; 3 * width as usize * height as usize];
        let picture = YuvBiPlanarImage {
            y_plane: y,
            y_stride: width,
            uv_plane: uv,
            uv_stride: width,
            width,
            height,
        };
        yuv_nv12_to_rgb(
            &picture,
            &mut rgb,
            3 * width,
            YuvRange::Limited,
            YuvStandardMatrix::Bt601,
            YuvConversionMode::Balanced,
        )
        .map_err(|e| e.to_string())?;
        jpeg(&rgb, width, height)
    }
}

#[cfg(target_os = "macos")]
mod platform {
    use dispatch2::{DispatchQueue, DispatchRetained};
    use objc2::rc::Retained;
    use objc2::runtime::{AnyObject, Bool, NSObject, ProtocolObject};
    use objc2::{define_class, msg_send, AnyThread, DefinedClass};
    use objc2_av_foundation::*;
    use objc2_core_media::{CMSampleBuffer, CMVideoFormatDescriptionGetDimensions};
    use objc2_core_video::{
        kCVPixelBufferPixelFormatTypeKey, kCVPixelFormatType_32BGRA, CVPixelBuffer,
        CVPixelBufferGetBaseAddress, CVPixelBufferGetBytesPerRow, CVPixelBufferGetHeight,
        CVPixelBufferGetWidth, CVPixelBufferLockBaseAddress, CVPixelBufferLockFlags,
        CVPixelBufferUnlockBaseAddress,
    };
    use objc2_foundation::{NSArray, NSDictionary, NSNumber, NSObjectProtocol, NSString};

    use super::*;

    fn video() -> Result<&'static AVMediaType, String> {
        unsafe { AVMediaTypeVideo }.ok_or_else(|| "AVFoundation has no video".into())
    }

    fn devices() -> Result<Retained<NSArray<AVCaptureDevice>>, String> {
        // `AVCaptureDeviceTypeExternal` is only in macOS 14 and later. Both have this value there.
        let external = NSString::from_str("AVCaptureDeviceTypeExternalUnknown");
        let kinds = [
            unsafe { AVCaptureDeviceTypeBuiltInWideAngleCamera },
            &external,
        ];
        let found = unsafe {
            AVCaptureDeviceDiscoverySession::discoverySessionWithDeviceTypes_mediaType_position(
                &NSArray::from_slice(&kinds),
                Some(video()?),
                AVCaptureDevicePosition::Unspecified,
            )
        };
        Ok(unsafe { found.devices() })
    }

    pub fn list() -> Result<Vec<CameraInfo>, String> {
        let cameras = devices()?;
        let cameras = cameras.iter().map(|camera| {
            let formats = unsafe { camera.formats() };
            let sizes = formats.iter().map(|format| {
                let size =
                    unsafe { CMVideoFormatDescriptionGetDimensions(&format.formatDescription()) };
                (size.width.max(0) as u32, size.height.max(0) as u32)
            });
            let (width, height) = sizes
                .max_by_key(|(width, height)| u64::from(*width) * u64::from(*height))
                .unwrap_or_default();
            CameraInfo {
                id: unsafe { camera.uniqueID() }.to_string(),
                name: unsafe { camera.localizedName() }.to_string(),
                width,
                height,
            }
        });
        Ok(cameras.collect())
    }

    /// Asks the user the first time. Until they have answered, this fails.
    fn check_permission() -> Result<(), String> {
        let video = video()?;
        match unsafe { AVCaptureDevice::authorizationStatusForMediaType(video) } {
            AVAuthorizationStatus::Authorized => Ok(()),
            AVAuthorizationStatus::NotDetermined => {
                let answered = block2::RcBlock::new(|_: Bool| {});
                unsafe {
                    AVCaptureDevice::requestAccessForMediaType_completionHandler(video, &answered);
                }
                Err("the user has not allowed the camera yet".into())
            }
            _ => Err(
                "Iris may not use the camera. Allow it in System Settings > Privacy & \
                      Security > Camera."
                    .into(),
            ),
        }
    }

    struct Ivars {
        pictures: Mutex<Pictures>,
    }

    define_class!(
        // SAFETY: NSObject has no subclassing requirements and Output doesn't implement Drop.
        #[unsafe(super(NSObject))]
        #[name = "IrisCameraOutput"]
        #[ivars = Ivars]
        struct Output;

        unsafe impl NSObjectProtocol for Output {}

        unsafe impl AVCaptureVideoDataOutputSampleBufferDelegate for Output {
            #[unsafe(method(captureOutput:didOutputSampleBuffer:fromConnection:))]
            fn did_output(
                &self,
                _output: &AVCaptureOutput,
                sample: &CMSampleBuffer,
                _connection: &AVCaptureConnection,
            ) {
                let mut pictures = self.ivars().pictures.lock();
                if !pictures.wanted() {
                    return;
                }
                let Some(picture) = (unsafe { sample.image_buffer() }) else {
                    return;
                };
                match encode(&picture) {
                    Ok(jpeg) => pictures.show(jpeg),
                    Err(e) => log::debug!("a picture was lost: {e}"),
                }
            }
        }
    );

    fn encode(picture: &CVPixelBuffer) -> Result<Bytes, String> {
        let (width, height) = (
            CVPixelBufferGetWidth(picture),
            CVPixelBufferGetHeight(picture),
        );
        let stride = CVPixelBufferGetBytesPerRow(picture);
        let mut rgb = Vec::with_capacity(3 * width * height);
        // SAFETY: the picture stays locked while it is read.
        unsafe {
            if CVPixelBufferLockBaseAddress(picture, CVPixelBufferLockFlags::ReadOnly) != 0 {
                return Err("CVPixelBufferLockBaseAddress failed".into());
            }
            let base = CVPixelBufferGetBaseAddress(picture).cast::<u8>();
            if !base.is_null() {
                for row in 0..height {
                    let row = std::slice::from_raw_parts(base.add(row * stride), 4 * width);
                    rgb.extend(row.chunks_exact(4).flat_map(|p| [p[2], p[1], p[0]]));
                }
            }
            CVPixelBufferUnlockBaseAddress(picture, CVPixelBufferLockFlags::ReadOnly);
        }
        if rgb.len() != 3 * width * height {
            return Err("the picture has no pixels".into());
        }
        jpeg(&rgb, width as u32, height as u32)
    }

    /// shortcut: a camera that is unplugged stays silent after it is back, watch for the notifications
    /// of `AVCaptureSession` if that turns out to matter.
    pub struct Device {
        session: Retained<AVCaptureSession>,
        _output: Retained<Output>,
        _queue: DispatchRetained<DispatchQueue>,
    }

    // SAFETY: AVFoundation lets sessions start and stop on any thread, and `OPEN` allows only one at a
    // time.
    unsafe impl Send for Device {}

    impl Device {
        pub fn open(id: &str, max: (u32, u32), pictures: Pictures) -> Result<Self, String> {
            check_permission()?;
            unsafe {
                let camera = AVCaptureDevice::deviceWithUniqueID(&NSString::from_str(id))
                    .ok_or("the camera is gone")?;
                let input = AVCaptureDeviceInput::deviceInputWithDevice_error(&camera)
                    .map_err(|e| e.localizedDescription().to_string())?;
                let session = AVCaptureSession::new();
                if !session.canAddInput(&input) {
                    return Err("the camera cannot be used".into());
                }
                session.addInput(&input);
                let preset = if max.0 >= 1280 {
                    AVCaptureSessionPreset1280x720
                } else {
                    AVCaptureSessionPreset640x480
                };
                if session.canSetSessionPreset(preset) {
                    session.setSessionPreset(preset);
                }

                let frames = AVCaptureVideoDataOutput::new();
                // SAFETY: Core Foundation's strings are Foundation's too.
                let key = &*(kCVPixelBufferPixelFormatTypeKey as *const _ as *const NSString);
                let bgra = NSNumber::new_u32(kCVPixelFormatType_32BGRA);
                let bgra: &AnyObject = &bgra;
                let settings = NSDictionary::from_slices(&[key], &[bgra]);
                frames.setVideoSettings(Some(&settings));
                let pictures = Mutex::new(pictures);
                let output = Output::alloc().set_ivars(Ivars { pictures });
                let output: Retained<Output> = msg_send![super(output), init];
                let queue = DispatchQueue::new("iris-camera", None);
                frames.setSampleBufferDelegate_queue(
                    Some(ProtocolObject::from_ref(&*output)),
                    Some(&queue),
                );
                if !session.canAddOutput(&frames) {
                    return Err("the camera's pictures cannot be read".into());
                }
                session.addOutput(&frames);
                session.startRunning();
                Ok(Self {
                    session,
                    _output: output,
                    _queue: queue,
                })
            }
        }
    }

    impl Drop for Device {
        fn drop(&mut self) {
            unsafe { self.session.stopRunning() };
        }
    }
}

#[cfg(not(any(windows, target_os = "macos")))]
mod platform {
    use super::*;

    pub struct Device;

    pub fn list() -> Result<Vec<CameraInfo>, String> {
        Err("cameras are not supported on this system".into())
    }

    impl Device {
        pub fn open(_: &str, _: (u32, u32), _: Pictures) -> Result<Self, String> {
            Err("cameras are not supported on this system".into())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fast_cameras_are_slowed_down_to_15_pictures_a_second() {
        let start = Instant::now();
        for (fps, shown) in [(10, 100), (15, 150), (20, 150), (30, 150), (60, 150)] {
            let mut pace = Pace::default();
            let times = (0..fps * 10).map(|n| start + Duration::from_secs(1) * n / fps);
            let count = times.filter(|time| pace.due(*time)).count();
            assert!(count.abs_diff(shown) <= 2, "{fps}: {count}");
        }
    }

    #[cfg(any(windows, target_os = "macos"))]
    #[test]
    fn pictures_get_the_huffman_tables_that_cameras_leave_out() {
        let rgb: Vec<u8> = (0..32 * 32 * 3).map(|n| (n * 7 % 256) as u8).collect();
        let whole = jpeg(&rgb, 32, 32).unwrap();
        assert_eq!(with_huffman_tables(&whole), whole);

        let mut bare = whole.to_vec();
        let tables: Vec<_> = segments(&whole).filter(|(_, s)| s[1] == 0xC4).collect();
        for (start, segment) in tables.iter().rev() {
            bare.drain(*start..start + segment.len());
        }
        assert!(bare.len() + 400 < whole.len());
        let decode = |jpeg: &[u8]| {
            image::load_from_memory_with_format(jpeg, image::ImageFormat::Jpeg).unwrap()
        };
        assert_eq!(decode(&with_huffman_tables(&bare)), decode(&whole));
        // Damaged ones are left to the decoder.
        for damaged in [&b""[..], b"\xFF\xD8\xFF", b"\xFF\xD8\xFF\xDB\xFF\xFF"] {
            with_huffman_tables(damaged);
        }
    }

    #[cfg(windows)]
    #[test]
    fn the_largest_format_that_fits_and_is_fast_enough_is_chosen() {
        use platform::{choose, fit, Format};

        let format = |index, mjpg, width, height, fps| Format {
            index,
            mjpg,
            width,
            height,
            fps,
        };
        // Like a common webcam, whose raw pictures are slow when they are large.
        let formats = [
            format(0, false, 640, 480, 30.0),
            format(1, false, 1280, 720, 10.0),
            format(2, true, 640, 480, 30.0),
            format(3, true, 1280, 720, 30.0),
            format(4, true, 1280, 720, 15.0),
            format(5, true, 1920, 1080, 30.0),
        ];
        let chosen = |formats: &[Format], max| choose(formats, max).map(|f| f.index);
        assert_eq!(chosen(&formats, (1280, 720)), Some(4));
        assert_eq!(chosen(&formats, (640, 480)), Some(2));
        assert_eq!(chosen(&formats[..2], (1280, 720)), Some(0));
        // Has to be scaled down.
        assert_eq!(chosen(&formats[3..], (640, 480)), Some(4));
        assert_eq!(chosen(&[], (640, 480)), None);

        assert_eq!(fit((1920, 1080), (640, 480)), (640, 360));
        assert_eq!(fit((320, 240), (640, 480)), (320, 240));
    }

    /// Holds with and without a camera.
    #[test]
    fn listed_cameras_can_be_told_apart() {
        let mut cameras = list_cameras().unwrap();
        println!("{cameras:?}");
        let count = cameras.len();
        cameras.sort_by(|a, b| a.id.cmp(&b.id));
        cameras.dedup_by(|a, b| a.id == b.id);
        assert_eq!(cameras.len(), count);
    }

    #[test]
    #[ignore = "turns the cameras of this computer on"]
    fn cameras_take_pictures_until_they_are_dropped() {
        for camera in list_cameras().unwrap() {
            let (sender, pictures) = std::sync::mpsc::channel();
            let opened = CameraCapturer::open(&camera.id, (640, 480), move |jpeg| {
                let _ = sender.send(jpeg);
            });
            let opened = opened.unwrap();
            for _ in 0..10 {
                let jpeg = pictures.recv_timeout(Duration::from_secs(10)).unwrap();
                let picture =
                    image::load_from_memory_with_format(&jpeg, image::ImageFormat::Jpeg).unwrap();
                assert!(picture.width() <= 640 && picture.height() <= 480);
            }
            drop(opened);
            // The sender goes with the viewer.
            while pictures.try_recv().is_ok() {}
            assert!(pictures.recv().is_err());
        }
    }
}
