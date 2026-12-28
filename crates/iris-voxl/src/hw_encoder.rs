//! The operating system's own H.264 and HEVC encoders, which need no extra toolchain: Media Foundation
//! on Windows and VideoToolbox on macOS. Both use the GPU when it can encode.

use std::borrow::Cow;

use iris_proto::protocol::VideoCodec;
use yuv::{
    bgra_to_yuv_nv12, BufferStoreMut, YuvBiPlanarImageMut, YuvConversionMode, YuvRange,
    YuvStandardMatrix,
};

use crate::encoder_trait::{Frame, FrameFormat};

#[cfg(target_os = "macos")]
pub use mac::VideoToolboxEncoder;
#[cfg(target_os = "windows")]
pub use win::MediaFoundationEncoder;
#[cfg(target_os = "windows")]
pub(crate) use win::{encodes_on, MfSession};

/// Whether this machine has a hardware H.264 encoder.
pub fn hardware_available() -> bool {
    #[cfg(target_os = "windows")]
    return win::hardware_available();
    // Every Mac that runs ScreenCaptureKit has one.
    #[cfg(not(target_os = "windows"))]
    cfg!(target_os = "macos")
}

/// Whether this machine has a hardware HEVC encoder. Takes a while to find out.
pub(crate) fn hevc_available() -> bool {
    #[cfg(target_os = "windows")]
    return win::hevc_available();
    #[cfg(target_os = "macos")]
    return mac::hevc_available();
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    false
}

/// The first `rows` rows of a plane, whose used part is `row` bytes. `None` if it is too small.
///
/// The converter goes by whole rows: it leaves out a last one that ends without its padding, so
/// that gets some, and takes the last ones there are for the last of the picture.
fn whole_rows(plane: &[u8], stride: usize, row: usize, rows: usize) -> Option<Cow<'_, [u8]>> {
    let len = stride.checked_mul(rows)?;
    if let Some(whole) = plane.get(..len) {
        return Some(Cow::Borrowed(whole));
    }
    let padding = stride.checked_sub(row)?;
    (plane.len() + padding >= len).then(|| {
        let mut padded = plane.to_vec();
        padded.resize(len, 0);
        Cow::Owned(padded)
    })
}

/// Converts BGRA to NV12 (BT.601 limited range, which Iris clients expect). `width` and `height`
/// are even, and `out` holds exactly `width * height * 3 / 2` bytes: Y, then interleaved UV.
pub fn bgra_to_nv12(
    bgra: &[u8],
    stride: usize,
    width: usize,
    height: usize,
    out: &mut [u8],
) -> Result<(), String> {
    let bgra = whole_rows(bgra, stride, width * 4, height).ok_or("the picture is too small")?;
    let (y, uv) = out
        .split_at_mut_checked(width * height)
        .ok_or("no room for the converted picture")?;
    let mut nv12 = YuvBiPlanarImageMut {
        y_plane: BufferStoreMut::Borrowed(y),
        y_stride: width as u32,
        uv_plane: BufferStoreMut::Borrowed(uv),
        uv_stride: width as u32,
        width: width as u32,
        height: height as u32,
    };
    bgra_to_yuv_nv12(
        &mut nv12,
        &bgra,
        stride as u32,
        YuvRange::Limited,
        YuvStandardMatrix::Bt601,
        YuvConversionMode::Balanced,
    )
    .map_err(|e| format!("converting a frame: {e}"))
}

/// Fills `out`, laid out as for [`bgra_to_nv12`], from a validated frame of any format.
#[cfg(any(target_os = "windows", target_os = "macos"))]
fn frame_to_nv12(frame: &Frame, width: usize, height: usize, out: &mut [u8]) -> Result<(), String> {
    #[cfg(target_os = "windows")]
    if let FrameFormat::Gpu(picture) = &frame.format {
        return picture.read(out);
    }
    if frame.format == FrameFormat::Bgra {
        let p = &frame.planes[0];
        return bgra_to_nv12(p.data, p.stride, width, height, out);
    }
    let (y, uv) = out.split_at_mut(width * height);
    let copy = |plane: usize, to: &mut [u8]| {
        let p = &frame.planes[plane];
        for (to, from) in to.chunks_exact_mut(width).zip(p.data.chunks(p.stride)) {
            to.copy_from_slice(&from[..width]);
        }
    };
    copy(0, y);
    if frame.format == FrameFormat::Nv12 {
        copy(1, uv);
        return Ok(());
    }
    let [_, u, v] = frame.planes else {
        unreachable!("validated I420 has three planes")
    };
    for (row, uv) in uv.chunks_exact_mut(width).enumerate() {
        let chroma = u.data[row * u.stride..]
            .iter()
            .zip(&v.data[row * v.stride..]);
        for (uv, (&u, &v)) in uv.chunks_exact_mut(2).zip(chroma) {
            uv.copy_from_slice(&[u, v]);
        }
    }
    Ok(())
}

const NAL_SLICE: u8 = 1;
const NAL_IDR: u8 = 5;
#[cfg(target_os = "windows")]
const NAL_SPS: u8 = 7;
/// The first type that isn't a slice.
const HEVC_VPS: u8 = 32;

/// The types of the NAL units in Annex B data, up to and including the first slice.
#[cfg(any(target_os = "windows", target_os = "macos", test))]
fn leading_nal_types(codec: VideoCodec, annex_b: &[u8]) -> Vec<u8> {
    let mut types = Vec::new();
    for w in annex_b.windows(4).filter(|w| w[..3] == [0, 0, 1]) {
        let (kind, is_slice) = if codec == VideoCodec::Hevc {
            let kind = w[3] >> 1 & 0x3f;
            (kind, kind < HEVC_VPS)
        } else {
            let kind = w[3] & 0x1f;
            (kind, matches!(kind, NAL_SLICE | NAL_IDR))
        };
        types.push(kind);
        if is_slice {
            break;
        }
    }
    types
}

/// Whether a packet with these [`leading_nal_types`] can be decoded without those before it.
#[cfg(any(target_os = "windows", target_os = "macos", test))]
fn starts_stream(codec: VideoCodec, types: &[u8]) -> bool {
    types.last().is_some_and(|kind| match codec {
        // IDR_W_RADL, IDR_N_LP and CRA.
        VideoCodec::Hevc => (19..=21).contains(kind),
        _ => *kind == NAL_IDR,
    })
}

/// Appends NAL units with 4-byte length prefixes to `out` as Annex B.
#[cfg(any(target_os = "macos", test))]
fn avcc_to_annex_b(mut avcc: &[u8], out: &mut Vec<u8>) -> Result<(), String> {
    while let Some((len, rest)) = avcc.split_first_chunk::<4>() {
        let nal = rest
            .get(..u32::from_be_bytes(*len) as usize)
            .ok_or("the encoder returned a truncated NAL unit")?;
        out.extend_from_slice(&[0, 0, 0, 1]);
        out.extend_from_slice(nal);
        avcc = &rest[nal.len()..];
    }
    Ok(())
}

#[cfg(target_os = "windows")]
mod win {
    use std::cmp::Reverse;
    use std::collections::VecDeque;
    use std::mem::ManuallyDrop;
    use std::sync::Arc;
    use std::time::Duration;

    use iris_proto::protocol::VideoCodec;
    use parking_lot::{Condvar, Mutex};
    use windows::core::{Interface, Ref, GUID, PWSTR};
    use windows::Win32::Foundation::{E_NOTIMPL, LUID};
    use windows::Win32::Graphics::Direct3D11::ID3D11Texture2D;
    use windows::Win32::Graphics::Dxgi::{
        CreateDXGIFactory1, IDXGIAdapter1, IDXGIFactory1, DXGI_ADAPTER_DESC1,
    };
    use windows::Win32::Media::MediaFoundation::*;
    use windows::Win32::System::Com::{
        CoDecrementMTAUsage, CoIncrementMTAUsage, CoTaskMemFree, CO_MTA_USAGE_COOKIE,
    };
    use windows::Win32::System::Variant::VARIANT;
    use windows_core::{implement, ComObject};

    use super::{frame_to_nv12, leading_nal_types, starts_stream, HEVC_VPS, NAL_SPS};
    use crate::encoder_trait::{EncodedPacket, EncoderConfig, Frame, FrameFormat, VideoEncoder};
    use crate::win::gpu::{references, Context, Gpu, GpuPicture};

    /// A hardware encoder that takes longer than this for a frame is given up on. The first
    /// frame, which sets up the GPU, can take a few hundred milliseconds.
    const TIMEOUT: Duration = Duration::from_secs(1);
    /// 0 is the fastest and 100 the best looking. More costs NVIDIA's encoders two to four times as
    /// long, for less than 1 dB.
    const SPEED: u32 = 0;
    /// AMD's HEVC encoder takes no longer for this, and looks much better.
    const AMD_HEVC_SPEED: u32 = 66;
    /// The smallest rate control buffer, in bytes, so that keyframes stay readable.
    const MIN_BUFFER: u32 = 128 * 1024;
    const NVIDIA: &str = "VEN_10DE";
    const AMD: &str = "VEN_1002";
    /// Input buffers to keep. Encoders may hold on to some after they return a packet.
    const INPUT_BUFFERS: usize = 3;

    /// Keeps COM and Media Foundation running. Both are counted per process, so unlike
    /// `CoInitializeEx` this may end on another thread.
    pub(crate) struct MfSession(CO_MTA_USAGE_COOKIE);

    // SAFETY: see above.
    unsafe impl Send for MfSession {}

    impl MfSession {
        pub(crate) fn start() -> Result<Self, String> {
            unsafe {
                let cookie = CoIncrementMTAUsage().context("CoIncrementMTAUsage")?;
                if let Err(e) = MFStartup(MF_VERSION, MFSTARTUP_LITE) {
                    let _ = CoDecrementMTAUsage(cookie);
                    return Err(e).context("MFStartup");
                }
                Ok(Self(cookie))
            }
        }
    }

    impl Drop for MfSession {
        fn drop(&mut self) {
            unsafe {
                let _ = MFShutdown();
                let _ = CoDecrementMTAUsage(self.0);
            }
        }
    }

    fn subtype(codec: VideoCodec) -> GUID {
        match codec {
            VideoCodec::Hevc => MFVideoFormat_HEVC,
            _ => MFVideoFormat_H264,
        }
    }

    /// The installed encoders from NV12 to `codec`, best first.
    fn encoders(codec: VideoCodec, kind: MFT_ENUM_FLAG) -> Vec<IMFActivate> {
        let video = |format| MFT_REGISTER_TYPE_INFO {
            guidMajorType: MFMediaType_Video,
            guidSubtype: format,
        };
        let (mut list, mut count) = (std::ptr::null_mut(), 0);
        unsafe {
            let found = MFTEnumEx(
                MFT_CATEGORY_VIDEO_ENCODER,
                kind | MFT_ENUM_FLAG_SORTANDFILTER,
                Some(&video(MFVideoFormat_NV12)),
                Some(&video(subtype(codec))),
                &mut list,
                &mut count,
            );
            if found.is_err() || list.is_null() {
                return Vec::new();
            }
            let encoders = (0..count as usize)
                .filter_map(|i| list.add(i).read())
                .collect();
            CoTaskMemFree(Some(list.cast()));
            encoders
        }
    }

    fn has_hardware(codec: VideoCodec) -> bool {
        MfSession::start().is_ok_and(|_session| !encoders(codec, MFT_ENUM_FLAG_HARDWARE).is_empty())
    }

    pub fn hardware_available() -> bool {
        has_hardware(VideoCodec::H264)
    }

    pub fn hevc_available() -> bool {
        has_hardware(VideoCodec::Hevc)
    }

    /// Whether a GPU has a hardware encoder of its own.
    pub(crate) fn encodes_on(luid: LUID) -> bool {
        MfSession::start().is_ok_and(|_session| {
            let mut all = encoders(VideoCodec::H264, MFT_ENUM_FLAG_HARDWARE).into_iter();
            all.any(|e| {
                unsafe { gpu(&e, Some(luid)) }.is_ok_and(|(_, desc)| desc.AdapterLuid == luid)
            })
        })
    }

    /// Video from the GPU vendor's encoder. H.264 comes from Microsoft's software one if none works.
    pub struct MediaFoundationEncoder {
        cfg: EncoderConfig,
        encoder: Transform,
        /// Which of the installed encoders `encoder` is.
        index: usize,
        /// The GPU that pictures were last on.
        home: Option<Arc<Gpu>>,
    }

    impl MediaFoundationEncoder {
        /// `first` is the format of the first frame, whose GPU is the best to encode on.
        pub fn new(cfg: &EncoderConfig, first: &FrameFormat) -> Result<Self, String> {
            cfg.validate()?;
            let home = match first {
                FrameFormat::Gpu(picture) => Some(picture.gpu.clone()),
                _ => None,
            };
            Self::open(cfg, 0, home)
        }

        /// Opens the first encoder that accepts `cfg`, leaving out the best `skip`. Those on the
        /// GPU `home` are the best, because they take its pictures as they are.
        pub(super) fn open(
            cfg: &EncoderConfig,
            skip: usize,
            home: Option<Arc<Gpu>>,
        ) -> Result<Self, String> {
            // Outlives the list.
            let _session = MfSession::start()?;
            let mut all = encoders(cfg.codec, MFT_ENUM_FLAG_HARDWARE);
            // Integrated GPUs encode at half the speed of discrete ones, which have more memory
            // of their own.
            all.sort_by_cached_key(|e| {
                let luid = home.as_ref().map(|h| h.luid);
                let desc = unsafe { gpu(e, luid) }.map_or(Default::default(), |(_, desc)| desc);
                Reverse((Some(desc.AdapterLuid) == luid, desc.DedicatedVideoMemory))
            });
            // Hardware H.264 beats software HEVC.
            if cfg.codec == VideoCodec::H264 {
                all.extend(encoders(cfg.codec, MFT_ENUM_FLAG_SYNCMFT));
            }
            let mut why = format!("no {:?} encoder is left to try", cfg.codec);
            for (index, activate) in all.iter().enumerate().skip(skip) {
                match Transform::open(activate, cfg, home.as_ref()) {
                    Ok(encoder) => {
                        let (w, h, codec) = (cfg.width, cfg.height, cfg.codec);
                        log::info!("encoding {w}x{h} {codec:?} with {}", encoder.name);
                        return Ok(Self {
                            cfg: cfg.clone(),
                            encoder,
                            index,
                            home,
                        });
                    }
                    Err(e) => {
                        log::debug!("{e}");
                        why = e;
                    }
                }
            }
            Err(why)
        }

        /// The name its vendor gave the encoder in use.
        pub fn name(&self) -> &str {
            &self.encoder.name
        }
    }

    impl VideoEncoder for MediaFoundationEncoder {
        fn encode(&mut self, frame: &Frame) -> Result<Option<EncodedPacket>, String> {
            frame.validate(&self.cfg)?;
            if let FrameFormat::Gpu(picture) = &frame.format {
                let is_its = |gpu: &Option<Arc<Gpu>>| {
                    gpu.as_ref().is_some_and(|g| Arc::ptr_eq(g, &picture.gpu))
                };
                // Only once, or one whose encoder doesn't work would be tried for every frame.
                if !is_its(&self.encoder.gpu) && !is_its(&self.home) {
                    *self = Self::open(&self.cfg, 0, Some(picture.gpu.clone()))?;
                }
            }
            loop {
                match self.encoder.encode(frame, &self.cfg) {
                    Ok(packet) => return Ok(packet),
                    // Some accept a size or a bitrate and then fail to encode, and a driver
                    // can go away at any time.
                    Err(e) => {
                        log::warn!("{} failed: {e}", self.encoder.name);
                        *self = Self::open(&self.cfg, self.index + 1, self.home.clone())
                            .map_err(|_| e)?;
                    }
                }
            }
        }

        fn request_keyframe(&mut self) {
            self.encoder.keyframe = true;
        }

        fn reconfigure(&mut self, cfg: &EncoderConfig) -> Result<(), String> {
            cfg.validate()?;
            // All but the bitrate.
            let fixed = |c: &EncoderConfig| (c.codec, c.width, c.height, c.fps);
            if fixed(cfg) == fixed(&self.cfg) && self.encoder.set_bitrate(cfg).is_ok() {
                self.cfg = cfg.clone();
            } else {
                *self = Self::open(cfg, 0, self.home.clone())?;
            }
            Ok(())
        }
    }

    /// Receives the event that was asked for, on a thread of Media Foundation.
    #[implement(IMFAsyncCallback)]
    #[derive(Default)]
    struct Raised {
        result: Mutex<Option<IMFAsyncResult>>,
        arrived: Condvar,
    }

    impl IMFAsyncCallback_Impl for Raised_Impl {
        fn GetParameters(&self, _: *mut u32, _: *mut u32) -> windows::core::Result<()> {
            // Has the defaults used.
            Err(E_NOTIMPL.into())
        }

        fn Invoke(&self, result: Ref<IMFAsyncResult>) -> windows::core::Result<()> {
            *self.result.lock() = result.cloned();
            self.arrived.notify_one();
            Ok(())
        }
    }

    /// One encoder that has been set up for a size.
    struct Transform {
        transform: IMFTransform,
        codec: ICodecAPI,
        name: String,
        /// Such as [`AMD`]. `None` for software.
        vendor: Option<String>,
        /// Hardware encoders are asynchronous: they say when they want input or have output.
        events: Option<IMFMediaEventGenerator>,
        raised: ComObject<Raised>,
        /// The one it encodes on, whose pictures it takes as they are.
        gpu: Option<Arc<Gpu>>,
        inputs_wanted: u32,
        outputs_ready: u32,
        keyframe: bool,
        /// Sample time of the next input. A counter, because encoders want it to increase.
        next_time: i64,
        /// `timestamp_us` of the frames with no packet yet.
        pending: VecDeque<u64>,
        inputs: Vec<IMFMediaBuffer>,
        // Last, so that it outlives the transform.
        _session: MfSession,
    }

    // SAFETY: Media Foundation's encoders and their objects are free-threaded, and `MfSession`
    // keeps the multithreaded apartment alive. `&mut self` rules out concurrent calls.
    unsafe impl Send for Transform {}

    impl Drop for Transform {
        fn drop(&mut self) {
            unsafe {
                let _ = self
                    .transform
                    .ProcessMessage(MFT_MESSAGE_NOTIFY_END_STREAMING, 0);
                // Asynchronous encoders hold on to the GPU until told to stop.
                if let Ok(s) = self.transform.cast::<IMFShutdown>() {
                    let _ = s.Shutdown();
                }
            }
        }
    }

    fn set(codec: &ICodecAPI, setting: &GUID, value: impl Into<VARIANT>) -> Result<(), String> {
        unsafe { codec.SetValue(setting, &value.into()) }.map_err(|e| e.to_string())
    }

    fn text(from: &IMFActivate, key: &GUID) -> Option<String> {
        let (mut text, mut len) = (PWSTR::null(), 0);
        unsafe {
            from.GetAllocatedString(key, &mut text, &mut len).ok()?;
            let copy = text.to_string().ok();
            CoTaskMemFree(Some(text.0.cast()));
            copy
        }
    }

    /// The GPU of a hardware encoder. If there are several from the encoder's vendor, that is
    /// `home` or else the one with the most memory. The drivers of virtual displays pose as the
    /// GPU they draw with, and come after it.
    unsafe fn gpu(
        activate: &IMFActivate,
        home: Option<LUID>,
    ) -> Result<(IDXGIAdapter1, DXGI_ADAPTER_DESC1), String> {
        // Such as VEN_1002.
        let vendor = text(activate, &MFT_ENUM_HARDWARE_VENDOR_ID_Attribute)
            .and_then(|v| u32::from_str_radix(v.trim_start_matches("VEN_"), 16).ok())
            .ok_or("no vendor")?;
        let factory: IDXGIFactory1 = CreateDXGIFactory1().context("CreateDXGIFactory1")?;
        let adapter = (0..)
            .map_while(|i| factory.EnumAdapters1(i).ok())
            .filter_map(|a| {
                let desc = a.GetDesc1().ok().filter(|d| d.VendorId == vendor)?;
                Some((a, desc))
            })
            .enumerate()
            .max_by_key(|(i, (_, desc))| {
                let at_home = Some(desc.AdapterLuid) == home;
                (at_home, desc.DedicatedVideoMemory, Reverse(*i))
            })
            .map(|(_, found)| found);
        adapter.ok_or("its GPU is not there".into())
    }

    /// Gives a hardware encoder a device on its GPU: that of `home` if it is there. AMD's doesn't
    /// start without one.
    unsafe fn attach_gpu(
        activate: &IMFActivate,
        home: Option<&Arc<Gpu>>,
        transform: &IMFTransform,
    ) -> Result<Arc<Gpu>, String> {
        let (adapter, desc) = gpu(activate, home.map(|h| h.luid))?;
        let gpu = match home {
            Some(home) if home.luid == desc.AdapterLuid && !home.is_lost() => home.clone(),
            _ => Gpu::on(&adapter)?,
        };
        let (mut token, mut manager) = (0, None);
        MFCreateDXGIDeviceManager(&mut token, &mut manager).context("MFCreateDXGIDeviceManager")?;
        let manager = manager.ok_or("no device manager")?;
        manager
            .ResetDevice(&gpu.device, token)
            .context("ResetDevice")?;
        // The transform takes its own reference.
        transform
            .ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, manager.as_raw() as usize)
            .context("MFT_MESSAGE_SET_D3D_MANAGER")?;
        Ok(gpu)
    }

    fn video_type(cfg: &EncoderConfig, format: &GUID) -> windows::core::Result<IMFMediaType> {
        let pair = |a: u32, b: u32| (a as u64) << 32 | b as u64;
        unsafe {
            let t = MFCreateMediaType()?;
            t.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
            t.SetGUID(&MF_MT_SUBTYPE, format)?;
            t.SetUINT64(&MF_MT_FRAME_SIZE, pair(cfg.width, cfg.height))?;
            t.SetUINT64(&MF_MT_FRAME_RATE, pair(cfg.fps, 1))?;
            t.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pair(1, 1))?;
            t.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
            // What `bgra_to_nv12` makes from an sRGB desktop.
            t.SetUINT32(&MF_MT_YUV_MATRIX, MFVideoTransferMatrix_BT601.0 as u32)?;
            t.SetUINT32(&MF_MT_VIDEO_NOMINAL_RANGE, MFNominalRange_16_235.0 as u32)?;
            t.SetUINT32(&MF_MT_VIDEO_PRIMARIES, MFVideoPrimaries_BT709.0 as u32)?;
            t.SetUINT32(&MF_MT_TRANSFER_FUNCTION, MFVideoTransFunc_sRGB.0 as u32)?;
            Ok(t)
        }
    }

    fn bits_per_second(cfg: &EncoderConfig) -> u32 {
        cfg.max_kbps.saturating_mul(1000)
    }

    impl Transform {
        fn open(
            activate: &IMFActivate,
            cfg: &EncoderConfig,
            home: Option<&Arc<Gpu>>,
        ) -> Result<Self, String> {
            let name = text(activate, &MFT_FRIENDLY_NAME_Attribute)
                .unwrap_or_else(|| "an unnamed encoder".into());
            Self::start(activate, cfg, home, &name).map_err(|e| format!("{name}: {e}"))
        }

        fn start(
            activate: &IMFActivate,
            cfg: &EncoderConfig,
            home: Option<&Arc<Gpu>>,
            name: &str,
        ) -> Result<Self, String> {
            let session = MfSession::start()?;
            unsafe {
                let transform: IMFTransform =
                    activate.ActivateObject().context("ActivateObject")?;
                let codec: ICodecAPI = transform.cast().context("ICodecAPI")?;
                let mut events = None;
                if let Ok(attributes) = transform.GetAttributes() {
                    if attributes.GetUINT32(&MF_TRANSFORM_ASYNC).unwrap_or(0) != 0 {
                        attributes
                            .SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1)
                            .context("unlocking")?;
                        events = Some(transform.cast().context("IMFMediaEventGenerator")?);
                    }
                }
                // Made here so that it is shut down if a later step fails.
                let mut encoder = Self {
                    transform,
                    codec,
                    name: name.into(),
                    vendor: text(activate, &MFT_ENUM_HARDWARE_VENDOR_ID_Attribute),
                    events,
                    raised: ComObject::default(),
                    gpu: None,
                    inputs_wanted: 0,
                    outputs_ready: 0,
                    keyframe: false,
                    next_time: 0,
                    pending: VecDeque::new(),
                    inputs: Vec::new(),
                    _session: session,
                };
                if encoder.events.is_some() {
                    encoder.gpu = attach_gpu(activate, home, &encoder.transform)
                        .inspect_err(|e| log::debug!("{name} gets no GPU device: {e}"))
                        .ok();
                }
                encoder.tune(cfg);

                let output = video_type(cfg, &subtype(cfg.codec)).context("output type")?;
                let profile = match cfg.codec {
                    VideoCodec::Hevc => eAVEncH265VProfile_Main_420_8.0,
                    _ => eAVEncH264VProfile_High.0,
                };
                output
                    .SetUINT32(&MF_MT_AVG_BITRATE, bits_per_second(cfg))
                    .and_then(|()| output.SetUINT32(&MF_MT_MPEG2_PROFILE, profile as u32))
                    .context("output type")?;
                let input = video_type(cfg, &MFVideoFormat_NV12).context("input type")?;
                let transform = &encoder.transform;
                // Encoders want the output type first.
                transform
                    .SetOutputType(0, &output, 0)
                    .context("SetOutputType")?;
                transform
                    .SetInputType(0, &input, 0)
                    .context("SetInputType")?;
                for message in [
                    MFT_MESSAGE_NOTIFY_BEGIN_STREAMING,
                    MFT_MESSAGE_NOTIFY_START_OF_STREAM,
                ] {
                    transform.ProcessMessage(message, 0).context("starting")?;
                }
                Ok(encoder)
            }
        }

        /// Asks for low delay. Every encoder supports some of this, so nothing here is fatal.
        fn tune(&self, cfg: &EncoderConfig) {
            let try_set = |what: &str, result: Result<(), String>| {
                if let Err(e) = result {
                    log::debug!("{} has no {what}: {e}", self.name);
                }
            };
            let mode = |m: eAVEncCommonRateControlMode| {
                set(
                    &self.codec,
                    &CODECAPI_AVEncCommonRateControlMode,
                    m.0 as u32,
                )
            };
            // With its small buffer, this keeps the delay low. The mode named "low delay" is a last
            // resort: AMD's pads every frame to the full bitrate, and decoders hold such a frame
            // back until the next one.
            let vbr = || {
                mode(eAVEncCommonRateControlMode_PeakConstrainedVBR)
                    .or_else(|_| mode(eAVEncCommonRateControlMode_LowDelayVBR))
            };
            try_set(
                "rate control",
                if self.is_from(NVIDIA) {
                    // The only one in which it follows changes of the bitrate. It doesn't pad,
                    // unlike AMD's.
                    mode(eAVEncCommonRateControlMode_CBR).or_else(|_| vbr())
                } else {
                    vbr()
                },
            );
            try_set("bitrate control", self.set_bitrate(cfg));
            try_set(
                "low latency mode",
                set(&self.codec, &CODECAPI_AVLowLatencyMode, true),
            );
            try_set(
                "B-frame control",
                set(&self.codec, &CODECAPI_AVEncMPVDefaultBPictureCount, 0u32),
            );
            let speed = if self.is_from(AMD) && cfg.codec == VideoCodec::Hevc {
                AMD_HEVC_SPEED
            } else {
                SPEED
            };
            try_set(
                "speed control",
                set(&self.codec, &CODECAPI_AVEncCommonQualityVsSpeed, speed),
            );
            // Clients ask for the keyframes they need; others only cost a burst of data.
            try_set(
                "keyframe interval",
                set(&self.codec, &CODECAPI_AVEncMPVGOPSize, u32::MAX)
                    .or_else(|_| set(&self.codec, &CODECAPI_AVEncMPVGOPSize, cfg.fps * 60)),
            );
        }

        fn is_from(&self, vendor: &str) -> bool {
            self.vendor.as_deref() == Some(vendor)
        }

        fn set_bitrate(&self, cfg: &EncoderConfig) -> Result<(), String> {
            let rate = bits_per_second(cfg);
            // Not every encoder has these.
            let _ = set(&self.codec, &CODECAPI_AVEncCommonMaxBitRate, rate);
            // In bytes: bounds how long a burst takes to send. AMD's keyframes need more than a tenth of
            // a second, after which the encoder would leave out pictures to make up for them.
            let part_of_second = if self.is_from(AMD) { 4 } else { 10 };
            let buffer = (rate / 8 / part_of_second).max(MIN_BUFFER);
            let _ = set(&self.codec, &CODECAPI_AVEncCommonBufferSize, buffer);
            set(&self.codec, &CODECAPI_AVEncCommonMeanBitRate, rate)
        }

        fn encode(
            &mut self,
            frame: &Frame,
            cfg: &EncoderConfig,
        ) -> Result<Option<EncodedPacket>, String> {
            if self.keyframe {
                set(&self.codec, &CODECAPI_AVEncVideoForceKeyFrame, 1u32)
                    .map_err(|e| format!("forcing a keyframe: {e}"))?;
            }
            let sample = self.input_sample(frame, cfg)?;
            self.wait(METransformNeedInput)?;
            unsafe { self.transform.ProcessInput(0, &sample, 0) }.context("ProcessInput")?;
            self.pending.push_back(frame.timestamp_us);

            let Some(mut data) = self.output()? else {
                return Ok(None);
            };
            let types = leading_nal_types(cfg.codec, &data);
            let is_keyframe = starts_stream(cfg.codec, &types);
            if is_keyframe {
                self.keyframe = false;
                let first_set = match cfg.codec {
                    VideoCodec::Hevc => HEVC_VPS,
                    _ => NAL_SPS,
                };
                if !types.contains(&first_set) {
                    let header = self.sequence_header().context("reading parameter sets")?;
                    data.splice(..0, header);
                }
            }
            Ok(Some(EncodedPacket {
                data: data.into(),
                is_keyframe,
                timestamp_us: self.pending.pop_front().ok_or("a packet without a frame")?,
            }))
        }

        fn input_sample(
            &mut self,
            frame: &Frame,
            cfg: &EncoderConfig,
        ) -> Result<IMFSample, String> {
            let (w, h) = (cfg.width as usize, cfg.height as usize);
            let len = w * h * 3 / 2;
            // 100 ns units.
            let duration = 10_000_000 / cfg.fps as i64;
            let buffer = match &frame.format {
                FrameFormat::Gpu(GpuPicture { texture, gpu })
                    if self.gpu.as_ref().is_some_and(|g| Arc::ptr_eq(g, gpu)) =>
                {
                    unsafe { MFCreateDXGISurfaceBuffer(&ID3D11Texture2D::IID, texture, 0, false) }
                        .context("MFCreateDXGISurfaceBuffer")?
                }
                _ => self.memory_buffer(frame, w, h, len)?,
            };
            unsafe {
                let sample = MFCreateSample().context("MFCreateSample")?;
                buffer
                    .SetCurrentLength(len as u32)
                    .and_then(|()| sample.AddBuffer(&buffer))
                    .and_then(|()| sample.SetSampleTime(self.next_time))
                    .and_then(|()| sample.SetSampleDuration(duration))
                    .context("preparing input")?;
                self.next_time += duration;
                Ok(sample)
            }
        }

        /// The frame as NV12 in main memory, which takes `len` bytes.
        fn memory_buffer(
            &mut self,
            frame: &Frame,
            w: usize,
            h: usize,
            len: usize,
        ) -> Result<IMFMediaBuffer, String> {
            unsafe {
                // Encoders that still read one have a reference to it.
                let buffer = match self.inputs.iter().find(|b| references(*b) == 1) {
                    Some(buffer) => buffer.clone(),
                    None => {
                        let new = MFCreateMemoryBuffer(len as u32).context("allocating input")?;
                        if self.inputs.len() < INPUT_BUFFERS {
                            self.inputs.push(new.clone());
                        }
                        new
                    }
                };
                let mut start = std::ptr::null_mut();
                buffer
                    .Lock(&mut start, None, None)
                    .context("locking input")?;
                // SAFETY: a `Transform` has one size, so the buffer was created with `len` bytes,
                // and it is locked.
                let to = std::slice::from_raw_parts_mut(start, len);
                let converted = frame_to_nv12(frame, w, h, to);
                buffer.Unlock().context("unlocking input")?;
                converted?;
                Ok(buffer)
            }
        }

        /// Waits until an asynchronous encoder has raised `event` once more than it was used.
        fn wait(&mut self, event: MF_EVENT_TYPE) -> Result<(), String> {
            let Some(events) = &self.events else {
                return Ok(());
            };
            loop {
                let count = if event == METransformNeedInput {
                    &mut self.inputs_wanted
                } else {
                    &mut self.outputs_ready
                };
                if *count > 0 {
                    *count -= 1;
                    return Ok(());
                }
                let raised = match unsafe { events.GetEvent(MF_EVENT_FLAG_NO_WAIT) } {
                    Err(e) if e.code() == MF_E_NO_EVENTS_AVAILABLE => {
                        next_event(events, &self.raised)?
                    }
                    raised => raised.context("GetEvent")?,
                };
                unsafe {
                    raised
                        .GetStatus()
                        .and_then(|status| status.ok())
                        .context("the encoder reported")?;
                    let kind = MF_EVENT_TYPE(raised.GetType().context("GetType")? as i32);
                    self.inputs_wanted += (kind == METransformNeedInput) as u32;
                    self.outputs_ready += (kind == METransformHaveOutput) as u32;
                }
            }
        }

        /// The next packet, or `None` when the encoder needs more input first.
        fn output(&mut self) -> Result<Option<Vec<u8>>, String> {
            // The first change is the encoder settling on its format. A second in a row would
            // mean that it refuses the type it offered.
            for _ in 0..3 {
                self.wait(METransformHaveOutput)?;
                let (result, sample) = unsafe {
                    let info = self
                        .transform
                        .GetOutputStreamInfo(0)
                        .context("GetOutputStreamInfo")?;
                    let allocates = (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0
                        | MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES.0)
                        as u32;
                    let sample = if info.dwFlags & allocates != 0 {
                        None
                    } else {
                        let sample = MFCreateSample().context("MFCreateSample")?;
                        MFCreateMemoryBuffer(info.cbSize)
                            .and_then(|buffer| sample.AddBuffer(&buffer))
                            .context("allocating output")?;
                        Some(sample)
                    };
                    let mut output = [MFT_OUTPUT_DATA_BUFFER {
                        pSample: ManuallyDrop::new(sample),
                        ..Default::default()
                    }];
                    let result = self.transform.ProcessOutput(0, &mut output, &mut 0);
                    let [output] = output;
                    drop(ManuallyDrop::into_inner(output.pEvents));
                    (result, ManuallyDrop::into_inner(output.pSample))
                };
                match result {
                    Ok(()) => {
                        let sample = sample.ok_or("the encoder returned no sample")?;
                        return read(&sample).context("reading a packet").map(Some);
                    }
                    Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => return Ok(None),
                    Err(e) if e.code() == MF_E_TRANSFORM_STREAM_CHANGE => unsafe {
                        self.transform
                            .GetOutputAvailableType(0, 0)
                            .and_then(|t| self.transform.SetOutputType(0, &t, 0))
                            .context("changing the output type")?;
                    },
                    Err(e) => return Err(e).context("ProcessOutput"),
                }
            }
            Err("the output format keeps changing".into())
        }

        /// The parameter sets, from encoders that keep them out of the stream.
        fn sequence_header(&self) -> windows::core::Result<Vec<u8>> {
            unsafe {
                let output = self.transform.GetOutputCurrentType(0)?;
                let mut header = vec![0; output.GetBlobSize(&MF_MT_MPEG_SEQUENCE_HEADER)? as usize];
                output.GetBlob(&MF_MT_MPEG_SEQUENCE_HEADER, &mut header, None)?;
                Ok(header)
            }
        }
    }

    /// Sleeps until there is an event. Unlike `GetEvent`, this doesn't wait forever for a driver
    /// that hangs. An encoder is given up on when this fails, so no event is asked for twice.
    fn next_event(
        events: &IMFMediaEventGenerator,
        raised: &ComObject<Raised>,
    ) -> Result<IMFMediaEvent, String> {
        let callback: IMFAsyncCallback = raised.to_interface();
        unsafe { events.BeginGetEvent(&callback, None) }.context("BeginGetEvent")?;
        let mut result = raised.result.lock();
        raised
            .arrived
            .wait_while_for(&mut result, |r| r.is_none(), TIMEOUT);
        let result = result.take().ok_or("the encoder stopped responding")?;
        unsafe { events.EndGetEvent(&result) }.context("EndGetEvent")
    }

    fn read(sample: &IMFSample) -> windows::core::Result<Vec<u8>> {
        unsafe {
            let buffer = sample.ConvertToContiguousBuffer()?;
            let (mut start, mut len) = (std::ptr::null_mut(), 0);
            buffer.Lock(&mut start, None, Some(&mut len))?;
            // SAFETY: locked, with `len` valid bytes.
            let data = std::slice::from_raw_parts(start, len as usize).to_vec();
            buffer.Unlock()?;
            Ok(data)
        }
    }
}

#[cfg(target_os = "macos")]
mod mac {
    use std::ffi::c_void;
    use std::ptr::{null, null_mut, NonNull};
    use std::sync::mpsc;
    use std::time::Duration;

    use iris_proto::protocol::VideoCodec;
    use objc2_core_foundation::{
        kCFBooleanFalse, kCFBooleanTrue, CFArray, CFBoolean, CFDictionary, CFNumber, CFRetained,
        CFString, CFType,
    };
    use objc2_core_media::{
        kCMTimeInvalid, kCMVideoCodecType_H264, kCMVideoCodecType_HEVC, CMFormatDescription,
        CMSampleBuffer, CMTime, CMVideoFormatDescriptionGetH264ParameterSetAtIndex,
        CMVideoFormatDescriptionGetHEVCParameterSetAtIndex,
    };
    use objc2_core_video::{
        kCVImageBufferColorPrimaries_ITU_R_709_2, kCVImageBufferTransferFunction_sRGB,
        kCVImageBufferYCbCrMatrix_ITU_R_601_4, kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange,
        CVPixelBuffer, CVPixelBufferCreate, CVPixelBufferGetBaseAddressOfPlane,
        CVPixelBufferGetBytesPerRowOfPlane, CVPixelBufferLockBaseAddress, CVPixelBufferLockFlags,
        CVPixelBufferUnlockBaseAddress,
    };
    use objc2_video_toolbox::{
        kVTCompressionPropertyKey_AllowFrameReordering, kVTCompressionPropertyKey_AverageBitRate,
        kVTCompressionPropertyKey_ColorPrimaries, kVTCompressionPropertyKey_DataRateLimits,
        kVTCompressionPropertyKey_ExpectedFrameRate, kVTCompressionPropertyKey_MaxFrameDelayCount,
        kVTCompressionPropertyKey_MaxKeyFrameInterval,
        kVTCompressionPropertyKey_PrioritizeEncodingSpeedOverQuality,
        kVTCompressionPropertyKey_ProfileLevel, kVTCompressionPropertyKey_RealTime,
        kVTCompressionPropertyKey_TransferFunction,
        kVTCompressionPropertyKey_UsingHardwareAcceleratedVideoEncoder,
        kVTCompressionPropertyKey_YCbCrMatrix, kVTEncodeFrameOptionKey_ForceKeyFrame,
        kVTProfileLevel_H264_High_AutoLevel, kVTProfileLevel_HEVC_Main_AutoLevel,
        kVTVideoEncoderSpecification_EnableHardwareAcceleratedVideoEncoder,
        kVTVideoEncoderSpecification_RequireHardwareAcceleratedVideoEncoder, VTCompressionSession,
        VTEncodeInfoFlags, VTSessionCopyProperty, VTSessionSetProperty,
    };

    use super::{avcc_to_annex_b, frame_to_nv12, leading_nal_types, starts_stream};
    use crate::encoder_trait::{EncodedPacket, EncoderConfig, Frame, FrameFormat, VideoEncoder};

    /// How long a packet may take before the encoder is told to finish it.
    const PATIENCE: Duration = Duration::from_millis(200);

    /// Video from VideoToolbox, one packet for every frame.
    pub struct VideoToolboxEncoder {
        cfg: EncoderConfig,
        session: Session,
        keyframe: bool,
        /// The encoder waits for further frames before it hands over a packet.
        holds_back: bool,
        /// Where pictures in main memory are converted.
        nv12: Vec<u8>,
        /// When the last frame was, in microseconds.
        last_time: i64,
    }

    struct Session(CFRetained<VTCompressionSession>);

    // SAFETY: VideoToolbox sessions may be used from any thread, and `&mut self` in
    // `VideoToolboxEncoder` rules out concurrent calls.
    unsafe impl Send for Session {}

    impl Drop for Session {
        fn drop(&mut self) {
            unsafe { self.0.invalidate() }
        }
    }

    /// What the output callback reports for one frame.
    #[derive(Default)]
    struct Output {
        status: i32,
        sample: Option<CFRetained<CMSampleBuffer>>,
    }

    unsafe extern "C-unwind" fn on_output(
        _session_context: *mut c_void,
        output: *mut c_void,
        status: i32,
        _info: VTEncodeInfoFlags,
        sample: *mut CMSampleBuffer,
    ) {
        // SAFETY: `output` is the sender that `encode` boxed for this frame, whose callback runs
        // only once. VideoToolbox passes a valid sample, which we retain to keep.
        unsafe {
            let output = Box::from_raw(output.cast::<mpsc::Sender<Output>>());
            let sample = NonNull::new(sample).map(|s| CFRetained::retain(s));
            let _ = output.send(Output { status, sample });
        }
    }

    fn check(operation: &str, status: i32) -> Result<(), String> {
        match status {
            0 => Ok(()),
            status => Err(format!("{operation} failed: {status}")),
        }
    }

    pub(super) fn hevc_available() -> bool {
        Session::create(VideoCodec::Hevc, 1920, 1080)
            .inspect_err(|e| log::debug!("no hardware HEVC: {e}"))
            .is_ok()
    }

    impl Session {
        /// One with the encoder's own settings.
        fn create(codec: VideoCodec, width: u32, height: u32) -> Result<Self, String> {
            let mut session = null_mut();
            let status = unsafe {
                // Hardware H.264 beats software HEVC.
                let (codec, hardware) = match codec {
                    VideoCodec::Hevc => (
                        kCMVideoCodecType_HEVC,
                        kVTVideoEncoderSpecification_RequireHardwareAcceleratedVideoEncoder,
                    ),
                    _ => (
                        kCMVideoCodecType_H264,
                        kVTVideoEncoderSpecification_EnableHardwareAcceleratedVideoEncoder,
                    ),
                };
                let encoder =
                    CFDictionary::<CFString, CFBoolean>::from_slices(&[hardware], &[yes()]);
                VTCompressionSession::create(
                    None,
                    width as i32,
                    height as i32,
                    codec,
                    Some(encoder.as_opaque()),
                    None,
                    None,
                    Some(on_output),
                    null_mut(),
                    NonNull::from(&mut session),
                )
            };
            check("VTCompressionSessionCreate", status)?;
            let session = NonNull::new(session).ok_or("VTCompressionSessionCreate: no session")?;
            // SAFETY: a Create function returned it, so the reference is ours.
            Ok(Self(unsafe { CFRetained::from_raw(session) }))
        }

        fn open(cfg: &EncoderConfig) -> Result<Self, String> {
            let session = Self::create(cfg.codec, cfg.width, cfg.height)?;
            session.set_bitrate(cfg)?;
            unsafe {
                session.set(kVTCompressionPropertyKey_RealTime, yes())?;
                let no = kCFBooleanFalse.expect("a constant");
                session.set(kVTCompressionPropertyKey_AllowFrameReordering, no)?;
                session.set(
                    kVTCompressionPropertyKey_ProfileLevel,
                    match cfg.codec {
                        VideoCodec::Hevc => kVTProfileLevel_HEVC_Main_AutoLevel,
                        _ => kVTProfileLevel_H264_High_AutoLevel,
                    },
                )?;
                // Apple's hardware prefers quality unless told otherwise, which takes too long
                // for 60 Retina pictures a second.
                session.try_set(
                    kVTCompressionPropertyKey_PrioritizeEncodingSpeedOverQuality,
                    yes(),
                );
                // Not every encoder has it, and `encode` waits for each packet anyway.
                let one = CFNumber::new_i32(1);
                session.try_set(kVTCompressionPropertyKey_MaxFrameDelayCount, &one);
                let fps = CFNumber::new_i32(cfg.fps as i32);
                session.set(kVTCompressionPropertyKey_ExpectedFrameRate, &fps)?;
                // Clients ask for the keyframes they need; others only cost a burst of data.
                let never = CFNumber::new_i32(i32::MAX);
                session.set(kVTCompressionPropertyKey_MaxKeyFrameInterval, &never)?;
                // What `bgra_to_nv12` makes from an sRGB desktop.
                session.set(
                    kVTCompressionPropertyKey_ColorPrimaries,
                    kCVImageBufferColorPrimaries_ITU_R_709_2,
                )?;
                session.set(
                    kVTCompressionPropertyKey_TransferFunction,
                    kCVImageBufferTransferFunction_sRGB,
                )?;
                session.set(
                    kVTCompressionPropertyKey_YCbCrMatrix,
                    kCVImageBufferYCbCrMatrix_ITU_R_601_4,
                )?;
            }
            let kind = match session.uses_hardware() {
                Some(true) => "hardware",
                Some(false) => "software",
                None => "unknown",
            };
            log::info!(
                "encoding {}x{} {} with VideoToolbox ({kind} encoder)",
                cfg.width,
                cfg.height,
                match cfg.codec {
                    VideoCodec::Hevc => "HEVC",
                    _ => "H.264",
                }
            );
            Ok(session)
        }

        /// `None` if the encoder doesn't say.
        fn uses_hardware(&self) -> Option<bool> {
            let mut value: *mut CFBoolean = null_mut();
            let status = unsafe {
                VTSessionCopyProperty(
                    &self.0,
                    kVTCompressionPropertyKey_UsingHardwareAcceleratedVideoEncoder,
                    None,
                    (&raw mut value).cast(),
                )
            };
            // SAFETY: a Copy function returned it, so the reference is ours.
            let value = unsafe { CFRetained::from_raw(NonNull::new(value)?) };
            (status == 0).then(|| value.as_bool())
        }

        fn set(&self, key: &CFString, value: &CFType) -> Result<(), String> {
            let status = unsafe { VTSessionSetProperty(&self.0, key, Some(value)) };
            check(&format!("setting {key}"), status)
        }

        fn set_bitrate(&self, cfg: &EncoderConfig) -> Result<(), String> {
            let rate = CFNumber::new_i64(cfg.max_kbps as i64 * 1000);
            self.set(unsafe { kVTCompressionPropertyKey_AverageBitRate }, &rate)?;
            // Apple's encoders go far beyond the average alone. This is the most bytes in any one
            // second, with room for a keyframe: right at the average, they would stay below it.
            let bytes = CFNumber::new_i64(cfg.max_kbps as i64 * 1000 / 8 * 5 / 4);
            let seconds = CFNumber::new_f64(1.0);
            let limits = CFArray::from_objects(&[&*bytes, &*seconds]);
            self.try_set(
                unsafe { kVTCompressionPropertyKey_DataRateLimits },
                limits.as_opaque(),
            );
            Ok(())
        }

        /// For what encoding works without.
        fn try_set(&self, key: &CFString, value: &CFType) {
            if let Err(e) = self.set(key, value) {
                log::warn!("{e}");
            }
        }
    }

    fn yes() -> &'static CFBoolean {
        unsafe { kCFBooleanTrue }.expect("a constant")
    }

    /// Copies packed NV12 into a new pixel buffer, whose rows may be padded.
    pub(super) fn pixel_buffer(
        nv12: &[u8],
        width: usize,
        height: usize,
    ) -> Result<CFRetained<CVPixelBuffer>, String> {
        unsafe {
            let mut buffer = null_mut();
            let status = CVPixelBufferCreate(
                None,
                width,
                height,
                kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange,
                None,
                NonNull::from(&mut buffer),
            );
            check("CVPixelBufferCreate", status)?;
            let buffer = NonNull::new(buffer).ok_or("CVPixelBufferCreate: no buffer")?;
            let buffer = CFRetained::from_raw(buffer);
            let flags = CVPixelBufferLockFlags(0);
            check(
                "CVPixelBufferLockBaseAddress",
                CVPixelBufferLockBaseAddress(&buffer, flags),
            )?;
            let (y, uv) = nv12.split_at(width * height);
            for (plane, data) in [y, uv].into_iter().enumerate() {
                let to = CVPixelBufferGetBaseAddressOfPlane(&buffer, plane).cast::<u8>();
                let stride = CVPixelBufferGetBytesPerRowOfPlane(&buffer, plane);
                for (row, line) in data.chunks_exact(width).enumerate() {
                    // SAFETY: while locked, each plane has these rows of `stride` bytes.
                    std::ptr::copy_nonoverlapping(line.as_ptr(), to.add(row * stride), width);
                }
            }
            CVPixelBufferUnlockBaseAddress(&buffer, flags);
            Ok(buffer)
        }
    }

    /// Appends SPS and PPS to `out`, for HEVC after the VPS.
    fn parameter_sets(
        codec: VideoCodec,
        format: &CMFormatDescription,
        out: &mut Vec<u8>,
    ) -> Result<(), String> {
        let hevc = codec == VideoCodec::Hevc;
        for index in 0..if hevc { 3 } else { 2 } {
            let (mut data, mut len) = (null(), 0);
            let (none, no_len) = (null_mut(), null_mut());
            let status = unsafe {
                if hevc {
                    CMVideoFormatDescriptionGetHEVCParameterSetAtIndex(
                        format, index, &mut data, &mut len, none, no_len,
                    )
                } else {
                    CMVideoFormatDescriptionGetH264ParameterSetAtIndex(
                        format, index, &mut data, &mut len, none, no_len,
                    )
                }
            };
            check("reading parameter sets", status)?;
            out.extend_from_slice(&[0, 0, 0, 1]);
            // SAFETY: valid for as long as `format`.
            out.extend_from_slice(unsafe { std::slice::from_raw_parts(data, len) });
        }
        Ok(())
    }

    impl VideoToolboxEncoder {
        pub fn new(cfg: &EncoderConfig) -> Result<Self, String> {
            cfg.validate()?;
            Ok(Self {
                cfg: cfg.clone(),
                session: Session::open(cfg)?,
                keyframe: true,
                holds_back: false,
                nv12: Vec::new(),
                last_time: -1,
            })
        }
    }

    impl VideoEncoder for VideoToolboxEncoder {
        fn encode(&mut self, frame: &Frame) -> Result<Option<EncodedPacket>, String> {
            frame.validate(&self.cfg)?;
            let (w, h) = (self.cfg.width as usize, self.cfg.height as usize);
            let picture = if let FrameFormat::PixelBuffer(picture) = &frame.format {
                picture.0.clone()
            } else {
                self.nv12.resize(w * h * 3 / 2, 0);
                frame_to_nv12(frame, w, h, &mut self.nv12)?;
                pixel_buffer(&self.nv12, w, h)?
            };
            // Times have to increase, also when a picture is encoded again.
            self.last_time = (frame.timestamp_us as i64).max(self.last_time + 1);

            let options = self.keyframe.then(|| {
                let key = unsafe { kVTEncodeFrameOptionKey_ForceKeyFrame };
                CFDictionary::<CFString, CFBoolean>::from_slices(&[key], &[yes()])
            });
            let (sender, packets) = mpsc::channel::<Output>();
            // The callback frees it. If VideoToolbox refuses the frame, it may never run; the few
            // bytes are lost then.
            let sender = Box::into_raw(Box::new(sender));
            let status = unsafe {
                self.session.0.encode_frame(
                    &picture,
                    CMTime::new(self.last_time, 1_000_000),
                    kCMTimeInvalid,
                    options.as_ref().map(|o| o.as_opaque()),
                    sender.cast(),
                    null_mut(),
                )
            };
            check("VTCompressionSessionEncodeFrame", status)?;
            // Only for this packet: finishing all frames also empties the encoder's pipeline.
            let ready = if self.holds_back {
                None
            } else {
                packets.recv_timeout(PATIENCE).ok()
            };
            let output = match ready {
                Some(output) => output,
                None => {
                    if !self.holds_back {
                        log::warn!("VideoToolbox holds packets back; finishing each frame");
                        self.holds_back = true;
                    }
                    let status = unsafe { self.session.0.complete_frames(kCMTimeInvalid) };
                    check("VTCompressionSessionCompleteFrames", status)?;
                    packets.try_recv().unwrap_or_default()
                }
            };
            check("encoding a frame", output.status)?;
            // A frame the encoder dropped to keep its bitrate.
            let Some(sample) = output.sample else {
                return Ok(None);
            };

            let mut avcc = Vec::new();
            let block = unsafe { sample.data_buffer() }.ok_or("a packet without data")?;
            avcc.resize(unsafe { block.data_length() }, 0u8);
            if let Some(to) = NonNull::new(avcc.as_mut_ptr().cast()) {
                let status = unsafe { block.copy_data_bytes(0, avcc.len(), to) };
                check("CMBlockBufferCopyDataBytes", status)?;
            }
            let mut data = Vec::with_capacity(avcc.len() + 128);
            avcc_to_annex_b(&avcc, &mut data)?;
            let codec = self.cfg.codec;
            let is_keyframe = starts_stream(codec, &leading_nal_types(codec, &data));
            if is_keyframe {
                self.keyframe = false;
                let format = unsafe { sample.format_description() }.ok_or("no packet format")?;
                let mut header = Vec::new();
                parameter_sets(codec, &format, &mut header)?;
                data.splice(..0, header);
            }
            Ok(Some(EncodedPacket {
                data: data.into(),
                is_keyframe,
                timestamp_us: frame.timestamp_us,
            }))
        }

        fn request_keyframe(&mut self) {
            self.keyframe = true;
        }

        fn reconfigure(&mut self, cfg: &EncoderConfig) -> Result<(), String> {
            cfg.validate()?;
            // All but the bitrate.
            let fixed = |c: &EncoderConfig| (c.codec, c.width, c.height, c.fps);
            if fixed(cfg) == fixed(&self.cfg) {
                self.session.set_bitrate(cfg)?;
            } else {
                self.session = Session::open(cfg)?;
                self.keyframe = true;
            }
            self.cfg = cfg.clone();
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn converts_reference_colours() {
        // BGR and the BT.601 limited-range Y, U, V it stands for.
        for (bgr, yuv) in [
            ([0, 0, 0], [16, 128, 128]),
            ([255, 255, 255], [235, 128, 128]),
            ([0, 0, 255], [82, 90, 240]),
            ([0, 255, 0], [144, 54, 34]),
            ([255, 0, 0], [41, 240, 110]),
        ] {
            let [b, g, r] = bgr;
            let mut out = [0; 6];
            bgra_to_nv12(&[b, g, r, 7].repeat(4), 8, 2, 2, &mut out).unwrap();
            let [y, u, v] = yuv;
            for (got, want) in out.iter().zip([y, y, y, y, u, v]) {
                assert!(got.abs_diff(want) <= 1, "{bgr:?}: {out:?}, want {yuv:?}");
            }
        }
    }

    #[test]
    fn conversion_skips_padding_and_lines_up_rows_across_bands() {
        // Every pair of rows has its own grey, and the padding is white.
        let (width, height, stride) = (6, 22, 32);
        let mut bgra = vec![255; stride * height];
        for (row, line) in bgra.chunks_exact_mut(stride).enumerate() {
            line[..width * 4].fill((row / 2 * 20) as u8);
        }
        // As a capture without padding after its last row.
        bgra.truncate(stride * (height - 1) + width * 4);
        let mut out = vec![0; width * height * 3 / 2];
        bgra_to_nv12(&bgra, stride, width, height, &mut out).unwrap();
        let (y, uv) = out.split_at(width * height);
        for (row, line) in y.chunks_exact(width).enumerate() {
            let grey = (row / 2 * 20) as i32;
            let want = (((220 * grey + 128) >> 8) + 16) as u8;
            let close = line.iter().all(|y| y.abs_diff(want) <= 1);
            assert!(close, "row {row}: {line:?}, want {want}");
        }
        assert!(uv.iter().all(|&c| c == 128), "{uv:?}");
    }

    #[test]
    fn length_prefixed_units_become_annex_b() {
        let mut out = Vec::new();
        avcc_to_annex_b(&[0, 0, 0, 2, 0x06, 9, 0, 0, 0, 1, 0x65], &mut out).unwrap();
        assert_eq!(out, [0, 0, 0, 1, 0x06, 9, 0, 0, 0, 1, 0x65]);
        assert_eq!(leading_nal_types(VideoCodec::H264, &out), [6, NAL_IDR]);
        assert!(avcc_to_annex_b(&[0, 0, 0, 9, 1], &mut Vec::new()).is_err());
    }

    #[test]
    fn hevc_keyframes_are_told_by_their_first_slice() {
        // VPS, SPS and PPS, then a slice and one more.
        let packet = |slice: u8| {
            [0x40, 0x42, 0x44, slice << 1, 0x02]
                .iter()
                .flat_map(|&header| [0, 0, 0, 1, header, 1, 0xaf])
                .collect::<Vec<u8>>()
        };
        // TRAIL_R, IDR_W_RADL, IDR_N_LP, CRA and a reserved type.
        for (slice, keyframe) in [(1, false), (19, true), (20, true), (21, true), (22, false)] {
            let types = leading_nal_types(VideoCodec::Hevc, &packet(slice));
            assert_eq!(types, [32, 33, 34, slice]);
            assert_eq!(starts_stream(VideoCodec::Hevc, &types), keyframe, "{slice}");
        }
        assert!(!starts_stream(VideoCodec::Hevc, &[]));
    }

    /// Pictures as ScreenCaptureKit hands them over, as big as a Retina display.
    #[cfg(target_os = "macos")]
    #[test]
    fn captured_pixel_buffers_decode_to_the_same_picture() {
        check_pixel_buffers(VideoCodec::H264);
        if mac::hevc_available() {
            check_pixel_buffers(VideoCodec::Hevc);
        }
    }

    #[cfg(target_os = "macos")]
    fn check_pixel_buffers(codec: VideoCodec) {
        use crate::encoder_trait::{EncoderConfig, VideoEncoder};
        use crate::mac::stream::PixelBuffer;

        let (width, height) = (3024, 1964);
        let mut cfg = EncoderConfig {
            codec,
            width,
            height,
            fps: 60,
            max_kbps: 35_000,
            min_kbps: 500,
        };
        let mut encoder = VideoToolboxEncoder::new(&cfg).unwrap();
        let mut decoder = decoder(codec);
        let encode = |encoder: &mut VideoToolboxEncoder, width: u32, level: u8| {
            let (w, h) = (width as usize, height as usize);
            let mut nv12 = vec![level; w * h * 3 / 2];
            nv12[w * h..].fill(128);
            let picture = PixelBuffer(mac::pixel_buffer(&nv12, w, h).unwrap());
            encoder.encode(&Frame {
                format: FrameFormat::PixelBuffer(picture),
                planes: &[],
                // The same every time, as when a picture is encoded again.
                timestamp_us: 7,
            })
        };
        for (i, level) in [60, 120, 180].into_iter().enumerate() {
            if i == 2 {
                cfg.max_kbps = 5_000;
                encoder.reconfigure(&cfg).unwrap();
            }
            let packet = encode(&mut encoder, width, level).unwrap().unwrap();
            assert_eq!((packet.is_keyframe, packet.timestamp_us), (i == 0, 7));
            let Some(decoder) = &mut decoder else {
                if packet.is_keyframe {
                    let types = leading_nal_types(codec, &packet.data);
                    assert_eq!(types[..3], [HEVC_VPS, 33, 34]);
                }
                continue;
            };
            let picture = decoder
                .decode(&packet.data, 7, 0, packet.is_keyframe)
                .unwrap()
                .expect("a picture for every packet");
            assert_eq!((picture.width, picture.height), (width, height));
            let bgra = picture.buffer.into_packed_bgra(width).unwrap();
            let got = bgra[bgra.len() / 2];
            let want = ((level as u32 - 16) * 255 / 219) as u8;
            assert!(got.abs_diff(want) <= 4, "frame {i}: {got}, want {want}");
        }
        assert!(encode(&mut encoder, width - 2, 60).is_err());
    }

    /// Encodes real pictures with every installed encoder, down to Microsoft's software one,
    /// and has the client's decoder show them again.
    #[cfg(target_os = "windows")]
    #[test]
    fn media_foundation_h264_decodes_to_the_same_picture() {
        let encoders = (0..)
            .take_while(|&skip| check_encoder(VideoCodec::H264, skip))
            .count();
        assert!(encoders > 0, "no encoder works");
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn media_foundation_hevc_decodes_to_the_same_picture() {
        let encoders = (0..)
            .take_while(|&skip| check_encoder(VideoCodec::Hevc, skip))
            .count();
        if encoders == 0 {
            println!("skipped: no hardware HEVC encoder works");
        }
    }

    /// The client's decoder. `None` on a computer that can only encode HEVC.
    #[cfg(any(target_os = "windows", target_os = "macos"))]
    fn decoder(codec: VideoCodec) -> Option<Box<dyn iris_decode::video::VideoDecoder>> {
        use iris_decode::video::{create_decoder, create_default_decoder, Codec};

        match codec {
            VideoCodec::Hevc => create_decoder(Codec::Hevc).ok(),
            _ => Some(create_default_decoder()),
        }
    }

    /// Returns false if there are not that many encoders.
    #[cfg(target_os = "windows")]
    fn check_encoder(codec: VideoCodec, skip: usize) -> bool {
        use crate::encoder_trait::{EncoderConfig, Plane, VideoEncoder};

        let mut cfg = EncoderConfig {
            codec,
            width: 1280,
            height: 720,
            fps: 60,
            max_kbps: 20_000,
            min_kbps: 500,
        };
        let Ok(mut encoder) = MediaFoundationEncoder::open(&cfg, skip, None) else {
            return false;
        };
        let mut decoder = decoder(codec);
        for (i, (w, h)) in [
            (1280, 720),
            (1280, 720),
            (1280, 720),
            (1920, 1080),
            (1920, 1080),
        ]
        .into_iter()
        .enumerate()
        {
            if (cfg.width, cfg.height) != (w, h) {
                (cfg.width, cfg.height) = (w, h);
                encoder.reconfigure(&cfg).unwrap();
            }
            if i == 2 {
                encoder.request_keyframe();
            }
            // Colour bars that move with every frame.
            let (width, height) = (w as usize, h as usize);
            let bar = |x: usize| match (x / 160 + i) % 4 {
                0 => [200, 40, 40, 255],
                1 => [40, 180, 40, 255],
                2 => [40, 40, 200, 255],
                _ => [220, 220, 220, 255],
            };
            let row: Vec<u8> = (0..width).flat_map(bar).collect();
            let packet = encoder
                .encode(&Frame {
                    format: FrameFormat::Bgra,
                    planes: &[Plane {
                        data: &row.repeat(height),
                        stride: width * 4,
                    }],
                    timestamp_us: i as u64,
                })
                .unwrap()
                .expect("a packet for every frame");
            println!("{}: {} bytes", encoder.name(), packet.data.len());
            assert!(
                packet.data.len() < 20_000,
                "padded, or the bars cost too much"
            );
            assert_eq!(packet.timestamp_us, i as u64);
            assert_eq!(packet.is_keyframe, [0, 2, 3].contains(&i), "frame {i}");
            if packet.is_keyframe {
                let types = leading_nal_types(codec, &packet.data);
                let sets: &[u8] = match codec {
                    VideoCodec::Hevc => &[HEVC_VPS, 33, 34],
                    _ => &[NAL_SPS, 8],
                };
                let found = types.iter().filter(|t| sets.contains(t));
                assert!(found.eq(sets), "{types:?}");
            }

            let Some(decoder) = &mut decoder else {
                continue;
            };
            let picture = decoder
                .decode(&packet.data, i as u64, 0, packet.is_keyframe)
                .unwrap()
                .expect("a picture for every packet");
            assert_eq!((picture.width, picture.height), (w, h));
            let stride = picture.width * 4;
            let data = picture.buffer.into_packed_bgra(picture.width).unwrap();
            for x in (80..width).step_by(160) {
                for y in [1, height / 2, height - 2] {
                    let got = &data[y * stride as usize + x * 4..][..3];
                    let want = bar(x);
                    let close = got.iter().zip(want).all(|(a, b)| a.abs_diff(b) <= 12);
                    assert!(close, "frame {i} at {x},{y}: {got:?}, want {want:?}");
                }
            }
        }
        true
    }

    /// A picture of blocks in random greys, others for every `seed`: more than there are bits
    /// for, but not so much that the worst quality is needed.
    #[cfg(target_os = "windows")]
    fn blocks(seed: usize, width: usize, height: usize) -> Vec<u8> {
        let grey = |x: usize, y: usize| {
            let mixed = (x / 4 * 7919 + y / 4 * 104_729 + seed * 15_485_863) as u32;
            (mixed.wrapping_mul(0x9e37_79b9) >> 24) as u8
        };
        (0..width * height)
            .flat_map(|i| [grey(i % width, i / width); 4])
            .collect()
    }

    /// Adaptive bitrates rely on this.
    #[cfg(target_os = "windows")]
    #[test]
    fn bitrates_change_without_a_keyframe() {
        check_bitrates(VideoCodec::H264);
        check_bitrates(VideoCodec::Hevc);
    }

    #[cfg(target_os = "windows")]
    fn check_bitrates(codec: VideoCodec) {
        use crate::encoder_trait::{EncoderConfig, Plane, VideoEncoder};

        let mut cfg = EncoderConfig {
            codec,
            width: 1280,
            height: 720,
            fps: 60,
            max_kbps: 18_000,
            min_kbps: 500,
        };
        let mut encoder = match MediaFoundationEncoder::new(&cfg, &FrameFormat::Bgra) {
            Err(e) if codec == VideoCodec::Hevc => {
                println!("skipped: {e}");
                return;
            }
            encoder => encoder.unwrap(),
        };
        if encoder.name() == "H264 Encoder MFT" {
            println!("skipped: Microsoft's encoder keeps the bitrate it started with");
            return;
        }
        let pictures: Vec<_> = (0..16).map(|i| blocks(i, 1280, 720)).collect();
        let mut at = 0;
        // Kilobits per second, once it has settled.
        let mut rate = |encoder: &mut MediaFoundationEncoder| {
            let mut sizes = Vec::new();
            for _ in 0..90 {
                let planes = [Plane {
                    data: &pictures[at % 16],
                    stride: 1280 * 4,
                }];
                let frame = Frame {
                    format: FrameFormat::Bgra,
                    planes: &planes,
                    timestamp_us: at as u64,
                };
                let packet = encoder.encode(&frame).unwrap().expect("a packet");
                assert_eq!(packet.is_keyframe, at == 0, "frame {at}");
                sizes.push(packet.data.len());
                at += 1;
            }
            sizes[30..].iter().sum::<usize>() * 8 / 1000
        };
        let fast = rate(&mut encoder);
        cfg.max_kbps = 6_000;
        encoder.reconfigure(&cfg).unwrap();
        let slow = rate(&mut encoder);
        println!("{}: {fast} and then {slow} kbit/s", encoder.name());
        assert!(slow < fast / 2, "{fast} and then {slow} kbit/s");
    }

    /// AMD's did, for keyframes that were too large for its buffer: the picture froze.
    #[cfg(target_os = "windows")]
    #[test]
    fn encoders_leave_out_no_pictures_after_a_keyframe() {
        use crate::encoder_trait::{EncoderConfig, Plane, VideoEncoder};

        const W: usize = 1920;
        const H: usize = 1080;
        const STEP: usize = 24;
        let difference = |a: &[u8], b: &[u8]| -> u64 {
            let bytes = a.iter().zip(b).step_by(41);
            bytes.map(|(a, b)| u64::from(a.abs_diff(*b))).sum()
        };
        // Scrolls, so that there is something new in each picture.
        let page = blocks(1, W, H + STEP * 20);
        let shown = |i: usize| &page[i * STEP * W * 4..][..W * H * 4];
        for codec in [VideoCodec::H264, VideoCodec::Hevc] {
            let cfg = EncoderConfig {
                codec,
                width: W as u32,
                height: H as u32,
                fps: 60,
                max_kbps: 18_000,
                min_kbps: 500,
            };
            for skip in 0.. {
                let Ok(mut encoder) = MediaFoundationEncoder::open(&cfg, skip, None) else {
                    break;
                };
                let Some(mut decoder) = decoder(codec) else {
                    break;
                };
                let mut frozen = Vec::new();
                for i in 0..20 {
                    let planes = [Plane {
                        data: shown(i),
                        stride: W * 4,
                    }];
                    let frame = Frame {
                        format: FrameFormat::Bgra,
                        planes: &planes,
                        timestamp_us: i as u64,
                    };
                    let packet = encoder.encode(&frame).unwrap().expect("a packet");
                    let picture = decoder
                        .decode(&packet.data, i as u64, 0, packet.is_keyframe)
                        .unwrap()
                        .expect("a picture");
                    let picture = picture.buffer.into_packed_bgra(W as u32).unwrap();
                    if i > 0 && difference(&picture, shown(i)) > difference(&picture, shown(i - 1))
                    {
                        frozen.push(i);
                    }
                }
                println!("{} {codec:?} freezes at {frozen:?}", encoder.name());
                assert!(frozen.is_empty(), "{} at {frozen:?}", encoder.name());
            }
        }
    }

    /// AMD's did, when they shared a device: clients got the pictures of others.
    #[cfg(target_os = "windows")]
    #[test]
    fn encoders_at_work_side_by_side_keep_to_their_own_pictures() {
        use crate::encoder_trait::{EncoderConfig, Plane, VideoEncoder};

        const SESSIONS: u8 = 8;
        std::thread::scope(|scope| {
            for session in 0..SESSIONS {
                scope.spawn(move || {
                    // Half of each, because their packets got mixed up too.
                    let codec = [VideoCodec::H264, VideoCodec::Hevc][session as usize % 2];
                    let cfg = EncoderConfig {
                        codec,
                        width: 1280,
                        height: 720,
                        fps: 60,
                        max_kbps: 18_000,
                        min_kbps: 500,
                    };
                    let amd = (0..)
                        .map_while(|skip| MediaFoundationEncoder::open(&cfg, skip, None).ok())
                        .find(|e| e.name().contains("AMD"));
                    let (Some(mut encoder), Some(mut decoder)) = (amd, decoder(codec)) else {
                        println!("skipped: no {codec:?} encoder of AMD");
                        return;
                    };
                    for i in 0..30u8 {
                        let grey = 40 + session * 20 + i % 2 * 10;
                        let frame = Frame {
                            format: FrameFormat::Bgra,
                            planes: &[Plane {
                                data: &vec![grey; 1280 * 720 * 4],
                                stride: 1280 * 4,
                            }],
                            timestamp_us: i as u64,
                        };
                        let packet = encoder.encode(&frame).unwrap().expect("a packet");
                        let picture = decoder
                            .decode(&packet.data, i as u64, 0, packet.is_keyframe)
                            .unwrap()
                            .expect("a picture");
                        let data = picture.buffer.into_packed_bgra(picture.width).unwrap();
                        let got = data[(360 * 1280 + 640) * 4];
                        assert!(
                            got.abs_diff(grey) <= 4,
                            "session {session}, frame {i}: {got}, want {grey}"
                        );
                    }
                });
            }
        });
    }

    /// With pictures from main memory in between, as while a UAC prompt shows.
    #[cfg(target_os = "windows")]
    #[test]
    fn encoders_take_pictures_from_gpus() {
        check_gpu_pictures(VideoCodec::H264);
        check_gpu_pictures(VideoCodec::Hevc);
    }

    #[cfg(target_os = "windows")]
    fn check_gpu_pictures(codec: VideoCodec) {
        use crate::encoder_trait::{EncoderConfig, Plane, VideoEncoder};
        use crate::win::gpu::{Gpu, Screen};

        let cfg = EncoderConfig {
            codec,
            width: 1280,
            height: 720,
            fps: 60,
            max_kbps: 18_000,
            min_kbps: 500,
        };
        for output in crate::win::outputs() {
            let screen = Gpu::on(&output.adapter)
                .and_then(|gpu| Ok((gpu.clone(), Screen::new(gpu, (1280, 720), 0, (1280, 720))?)));
            let (gpu, mut screen) = match screen {
                Ok(screen) => screen,
                Err(e) => {
                    println!("skipped a GPU: {e}");
                    continue;
                }
            };
            // Those elsewhere, down to the software one, get a copy.
            for skip in 0.. {
                let opened = MediaFoundationEncoder::open(&cfg, skip, Some(gpu.clone()));
                let Ok(mut encoder) = opened else { break };
                let name = encoder.name().to_string();
                let mut decoder = decoder(codec);
                for i in 0..12u8 {
                    let colour = [20 * i, 255 - 20 * i, 100, 255];
                    let bgra = colour.repeat(1280 * 720);
                    let planes = [Plane {
                        data: &bgra,
                        stride: 1280 * 4,
                    }];
                    screen.upload(&bgra);
                    let in_memory = i % 4 == 3;
                    let frame = Frame {
                        format: if in_memory {
                            FrameFormat::Bgra
                        } else {
                            FrameFormat::Gpu(screen.picture(None).unwrap().unwrap())
                        },
                        planes: if in_memory { &planes } else { &[] },
                        timestamp_us: i as u64,
                    };
                    let packet = encoder.encode(&frame).unwrap().expect("a packet");
                    assert_eq!(packet.is_keyframe, i == 0, "{name}, frame {i}");
                    let Some(decoder) = &mut decoder else {
                        continue;
                    };
                    let picture = decoder
                        .decode(&packet.data, i as u64, 0, packet.is_keyframe)
                        .unwrap()
                        .expect("a picture");
                    let stride = picture.width * 4;
                    let data = picture.buffer.into_packed_bgra(picture.width).unwrap();
                    let got = &data[360 * stride as usize + 640 * 4..][..3];
                    let close = got.iter().zip(colour).all(|(a, b)| a.abs_diff(b) <= 12);
                    assert!(close, "{name}, frame {i}: {got:?}, want {colour:?}");
                }
                assert_eq!(encoder.name(), name, "it was given up on");
                println!("{name}: ok");
            }
        }
    }

    /// Prints what each step takes for text that scrolls over the whole picture, and checks the
    /// encoder that would be used.
    #[cfg(target_os = "windows")]
    #[test]
    #[ignore = "measures this machine: run alone, with --release and --nocapture"]
    fn keeps_up_with_60_fps() {
        check_speed(VideoCodec::H264);
        check_speed(VideoCodec::Hevc);
    }

    #[cfg(target_os = "windows")]
    fn check_speed(codec: VideoCodec) {
        use crate::encoder_trait::{EncoderConfig, Plane, VideoEncoder};
        use std::time::{Duration, Instant};

        const FRAMES: usize = 60;
        for (w, h, encode_limit, decode_limit) in [
            (1920, 1080, 6.0, 5.0),
            (2560, 1440, 8.0, 7.0),
            (3840, 2160, 12.0, 10.0),
        ] {
            let cfg = EncoderConfig {
                codec,
                width: w,
                height: h,
                fps: 60,
                max_kbps: 35_000,
                min_kbps: 500,
            };
            let (width, height) = (w as usize, h as usize);
            // Glyph-like blocks, in a page taller than the screen.
            let extra = FRAMES * 8;
            let mut page = vec![245u8; width * 4 * (height + extra)];
            for (row, line) in page.chunks_exact_mut(width * 4).enumerate() {
                for (x, pixel) in line.chunks_exact_mut(4).enumerate() {
                    let glyph = (x / 2 * 7919) ^ (row / 2 * 104_729) ^ (row / 16 * 31);
                    if row % 16 < 11 && glyph % 5 < 2 {
                        pixel.copy_from_slice(&[40, 40, (row / 16 % 200) as u8, 255]);
                    }
                }
            }
            let mut nv12 = vec![0; width * height * 3 / 2];
            let ms = |d: Duration| d.as_secs_f64() * 1000.0 / FRAMES as f64;
            let shown = |i: usize| &page[i * 8 * width * 4..][..width * height * 4];
            let began = Instant::now();
            for i in 0..FRAMES {
                bgra_to_nv12(shown(i), width * 4, width, height, &mut nv12).unwrap();
            }
            println!("{w}x{h}: converting takes {:.2} ms", ms(began.elapsed()));

            for skip in 0.. {
                let Ok(mut encoder) = MediaFoundationEncoder::open(&cfg, skip, None) else {
                    break;
                };
                let mut decoder = decoder(codec);
                let (mut encoding, mut decoding, mut bytes) = (Duration::ZERO, Duration::ZERO, 0);
                // The first frame sets up the GPU.
                for i in 0..=FRAMES {
                    let planes = [Plane {
                        data: shown(i.saturating_sub(1)),
                        stride: width * 4,
                    }];
                    let frame = Frame {
                        format: FrameFormat::Bgra,
                        planes: &planes,
                        timestamp_us: i as u64,
                    };
                    let began = Instant::now();
                    let packet = encoder.encode(&frame).unwrap().expect("a packet");
                    let encoded = began.elapsed();
                    let began = Instant::now();
                    if let Some(decoder) = &mut decoder {
                        decoder
                            .decode(&packet.data, i as u64, 0, packet.is_keyframe)
                            .unwrap()
                            .expect("a picture");
                    }
                    if i > 0 {
                        encoding += encoded;
                        decoding += began.elapsed();
                        bytes += packet.data.len();
                    }
                }
                let (encoding, decoding) = (ms(encoding), ms(decoding));
                println!(
                    "{w}x{h}: {} takes {encoding:.2} ms with converting, {} {decoding:.2} ms, {} KB a frame",
                    encoder.name(),
                    decoder.as_ref().map_or("not decoding", |d| d.backend_name()),
                    bytes / FRAMES / 1000,
                );
                if skip == 0 {
                    assert!(encoding < encode_limit, "encoding takes {encoding:.2} ms");
                    assert!(decoding < decode_limit, "decoding takes {decoding:.2} ms");
                }
            }
        }
    }
}
