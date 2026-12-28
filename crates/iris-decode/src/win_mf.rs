//! H.264 and HEVC decoding with Windows' Media Foundation decoders, on the GPU where there is one.

use std::borrow::Cow;
use std::cmp::Reverse;
use std::collections::VecDeque;
use std::mem::ManuallyDrop;
use std::time::{Duration, Instant};

use windows::core::{Interface, Result as WinResult};
use windows::Win32::Foundation::{E_UNEXPECTED, HMODULE};
use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_UNKNOWN;
use windows::Win32::Graphics::Direct3D11::{
    D3D11CreateDevice, ID3D11Device, ID3D11Multithread, ID3D11Texture2D, ID3D11VideoDevice,
    D3D11_CPU_ACCESS_READ, D3D11_CREATE_DEVICE_VIDEO_SUPPORT, D3D11_DECODER_PROFILE_HEVC_VLD_MAIN,
    D3D11_MAPPED_SUBRESOURCE, D3D11_MAP_READ, D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC,
    D3D11_USAGE_STAGING,
};
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_NV12;
use windows::Win32::Graphics::Dxgi::{CreateDXGIFactory1, IDXGIAdapter1, IDXGIFactory1};
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::{
    CoCreateInstance, CoDecrementMTAUsage, CoIncrementMTAUsage, CoTaskMemFree,
    CLSCTX_INPROC_SERVER, CO_MTA_USAGE_COOKIE,
};

use yuv::{yuv_nv12_to_bgra, YuvBiPlanarImage, YuvConversionMode, YuvRange, YuvStandardMatrix};

use crate::h264::{nal_units, Bits, NalUnitType};
use crate::hevc;
use crate::video::{Codec, DecodeError, DecodedFrame, FrameBuffer, VideoDecoder};
use crate::win_shared::{Converter, SharedPicture};

/// How long to wait for a picture that is still being decoded. Only damaged frames take this long.
const PICTURE_TIMEOUT: Duration = Duration::from_millis(100);

/// Names the step that failed.
pub(crate) trait Context<T> {
    fn context(self, operation: &'static str) -> Result<T, DecodeError>;
}

impl<T> Context<T> for WinResult<T> {
    fn context(self, operation: &'static str) -> Result<T, DecodeError> {
        self.map_err(|e| DecodeError::Platform {
            operation,
            status: e.code().0,
        })
    }
}

/// Keeps COM and Media Foundation running. Both are counted per process, so unlike
/// `CoInitializeEx` this may end on another thread.
struct MfSession(CO_MTA_USAGE_COOKIE);

impl MfSession {
    fn start() -> Result<Self, DecodeError> {
        unsafe {
            let cookie = CoIncrementMTAUsage().context("CoIncrementMTAUsage")?;
            if let Err(error) = MFStartup(MF_VERSION, MFSTARTUP_LITE) {
                let _ = CoDecrementMTAUsage(cookie);
                return Err(error).context("MFStartup");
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

/// How the decoder lays out its NV12 pictures.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub(crate) struct OutputLayout {
    /// Rows in the buffer, which has whole macroblocks: 1088 for 1080p.
    coded_height: usize,
    /// Bytes per row in buffers that do not say themselves.
    stride: usize,
    /// The visible part.
    pub(crate) x: usize,
    pub(crate) y: usize,
    pub(crate) width: usize,
    pub(crate) height: usize,
}

pub struct MfDecoder {
    codec: Codec,
    transform: IMFTransform,
    hardware: bool,
    layout: OutputLayout,
    awaiting_keyframe: bool,
    /// Sample time of the next input. A counter, so that repeated host timestamps stay distinct.
    next_id: i64,
    /// Sample time, `timestamp_us` and `display_gen` of the inputs with no picture yet.
    pending: VecDeque<(i64, u64, u32)>,
    /// Where frames are read from the GPU, and its size.
    staging: Option<((u32, u32), ID3D11Texture2D)>,
    /// Whether pictures can stay on the GPU, because windows are drawn by the same one.
    shares: bool,
    converter: Option<Converter>,
    // Last, so that it outlives the transform.
    _session: MfSession,
}

// SAFETY: the decoder MFT and the Media Foundation objects it hands out are free-threaded, and
// `MfSession` keeps the multithreaded apartment alive. `&mut self` rules out concurrent calls.
unsafe impl Send for MfDecoder {}

impl MfDecoder {
    /// Decodes on the GPU. Without a usable one, H.264 is decoded in software and HEVC not at all:
    /// its software decoder holds a picture back, in spite of `MF_LOW_LATENCY`.
    ///
    /// [`DecodeError::NoDecoder`] if Windows has none for HEVC, which is an optional extension.
    pub fn new(codec: Codec) -> Result<Self, DecodeError> {
        let decoder = Self::open(codec, true);
        if codec == Codec::Hevc {
            return decoder;
        }
        decoder.or_else(|error| {
            tracing::warn!(%error, "no GPU H.264 decoding, using software");
            Self::open(codec, false)
        })
    }

    fn open(codec: Codec, hardware: bool) -> Result<Self, DecodeError> {
        let session = MfSession::start()?;
        unsafe {
            let (transform, subtype): (IMFTransform, _) = match codec {
                Codec::H264 => (
                    CoCreateInstance(&CLSID_MSH264DecoderMFT, None, CLSCTX_INPROC_SERVER)
                        .context("creating the H.264 decoder")?,
                    MFVideoFormat_H264,
                ),
                Codec::Hevc => (hevc_transform()?, MFVideoFormat_HEVC),
            };
            transform
                .GetAttributes()
                .and_then(|a| a.SetUINT32(&MF_LOW_LATENCY, 1))
                .context("enabling low latency")?;
            let shares = hardware && attach_gpu(&transform, codec).context("attaching the GPU")?;

            let input = MFCreateMediaType().context("MFCreateMediaType")?;
            input
                .SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)
                .and_then(|()| input.SetGUID(&MF_MT_SUBTYPE, &subtype))
                .and_then(|()| match codec {
                    Codec::H264 => Ok(()),
                    // It offers no usable output without a size. The stream's own replaces it.
                    Codec::Hevc => input.SetUINT64(&MF_MT_FRAME_SIZE, 1920 << 32 | 1080),
                })
                .and_then(|()| transform.SetInputType(0, &input, 0))
                .context("setting the input type")?;

            let mut decoder = Self {
                codec,
                transform,
                hardware,
                layout: OutputLayout::default(),
                awaiting_keyframe: true,
                next_id: 0,
                pending: VecDeque::new(),
                staging: None,
                shares,
                converter: None,
                _session: session,
            };
            decoder.negotiate_output()?;
            decoder
                .transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)
                .context("starting the decoder")?;
            Ok(decoder)
        }
    }

    /// Picks NV12 output and reads the layout of the current stream.
    fn negotiate_output(&mut self) -> Result<(), DecodeError> {
        unsafe {
            for index in 0.. {
                // Fails once the types run out.
                let output = self
                    .transform
                    .GetOutputAvailableType(0, index)
                    .context("finding an NV12 output type")?;
                if output.GetGUID(&MF_MT_SUBTYPE).ok() != Some(MFVideoFormat_NV12) {
                    continue;
                }
                self.transform
                    .SetOutputType(0, &output, 0)
                    .context("setting the output type")?;
                self.layout = read_layout(&output).context("reading the output type")?;
                break;
            }
        }
        Ok(())
    }

    fn decode_unit(&mut self, annex_b: &[u8]) -> Result<Option<IMFSample>, DecodeError> {
        unsafe {
            let sample = memory_sample(annex_b.len()).context("allocating input")?;
            let buffer = sample.GetBufferByIndex(0).context("reading input")?;
            let mut to = std::ptr::null_mut();
            buffer.Lock(&mut to, None, None).context("locking input")?;
            std::ptr::copy_nonoverlapping(annex_b.as_ptr(), to, annex_b.len());
            buffer.Unlock().context("unlocking input")?;
            buffer
                .SetCurrentLength(annex_b.len() as u32)
                .and_then(|()| sample.SetSampleTime(self.next_id))
                .context("preparing input")?;
            self.transform
                .ProcessInput(0, &sample, 0)
                .context("ProcessInput")?;
        }
        // The decoder works on threads of its own, and also asks for more input while they are busy
        // with this one. Draining it would wait for them, but drops the reference frames.
        let has_picture = match self.codec {
            Codec::H264 => nal_units(annex_b)
                .any(|nal| matches!(nal.unit_type, NalUnitType::Slice | NalUnitType::Idr)),
            Codec::Hevc => hevc::nal_units(annex_b).any(|nal| nal.unit_type.is_vcl()),
        };
        let deadline = Instant::now() + PICTURE_TIMEOUT;
        let (mut newest, mut done) = (None, !has_picture);
        loop {
            while let Some(sample) = self.next_output()? {
                let time = unsafe { sample.GetSampleTime() }.context("reading the frame time")?;
                done |= time >= self.next_id;
                newest = Some(sample);
            }
            if done || Instant::now() >= deadline {
                return Ok(newest);
            }
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    /// One decoded picture, or `None` when the decoder needs more input.
    fn next_output(&mut self) -> Result<Option<IMFSample>, DecodeError> {
        // The first change is the new size. A second in a row would mean that the decoder
        // refuses the type it offered.
        for _ in 0..3 {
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
                    Some(memory_sample(info.cbSize as usize).context("allocating output")?)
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
                Ok(()) => return Ok(sample),
                Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => return Ok(None),
                Err(e) if e.code() == MF_E_TRANSFORM_STREAM_CHANGE => self.negotiate_output()?,
                Err(e) => return Err(e).context("ProcessOutput"),
            }
        }
        Err(DecodeError::InvalidData("the video format keeps changing"))
    }

    fn read_frame(&mut self, sample: &IMFSample) -> Result<DecodedFrame, DecodeError> {
        let id = unsafe { sample.GetSampleTime() }.context("reading the frame time")?;
        // Pictures come out in order, so earlier inputs will never have one. The time can fall
        // between inputs: the decoder makes one up for each extra picture in a unit.
        let mut source = None;
        while self.pending.front().is_some_and(|p| p.0 <= id) {
            source = self.pending.pop_front();
        }
        let (_, timestamp_us, display_gen) =
            source.ok_or(DecodeError::InvalidData("a frame that was never sent"))?;

        let OutputLayout { width, height, .. } = self.layout;
        let buffer = match self.share_picture(sample) {
            Some(picture) => FrameBuffer::Shared(picture),
            None => FrameBuffer::BgraCpu {
                data: self.read_picture(sample)?.into(),
                stride: width as u32 * 4,
            },
        };
        Ok(DecodedFrame {
            width: width as u32,
            height: height as u32,
            timestamp_us,
            display_gen,
            buffer,
        })
    }

    /// Converts a frame without reading it from the GPU. `None` if that doesn't work here.
    fn share_picture(&mut self, sample: &IMFSample) -> Option<SharedPicture> {
        if !self.shares {
            return None;
        }
        let shared = unsafe { sample.GetBufferByIndex(0).and_then(|b| b.cast()) }
            .context("reading a frame")
            .and_then(|buffer| {
                let (texture, index) = unsafe { frame_texture(&buffer) }?;
                let device = unsafe { texture.GetDevice() }.context("reading a frame's GPU")?;
                let converter = match &mut self.converter {
                    Some(converter) if converter.fits(&device, &self.layout) => converter,
                    outdated => outdated.insert(Converter::new(device, self.layout)?),
                };
                converter.convert(&texture, index)
            });
        shared
            .inspect_err(|error| {
                tracing::warn!(%error, "pictures go through main memory");
                self.shares = false;
            })
            .ok()
    }

    fn read_picture(&mut self, sample: &IMFSample) -> Result<Vec<u8>, DecodeError> {
        unsafe {
            let buffer = sample.GetBufferByIndex(0).context("reading a frame")?;
            if let Ok(buffer) = buffer.cast::<IMFDXGIBuffer>() {
                return self.read_texture(&buffer);
            }
            let (mut start, mut len) = (std::ptr::null_mut(), 0);
            buffer
                .Lock(&mut start, None, Some(&mut len))
                .context("locking a frame")?;
            // SAFETY: locked, with `len` valid bytes.
            let picture = convert(start, len as usize, self.layout.stride, &self.layout);
            buffer.Unlock().context("unlocking a frame")?;
            picture
        }
    }

    /// Reads a frame from the GPU. Locking `buffer` would too, but several times slower, because
    /// that makes a new staging texture for every frame.
    unsafe fn read_texture(&mut self, buffer: &IMFDXGIBuffer) -> Result<Vec<u8>, DecodeError> {
        let (texture, index) = frame_texture(buffer)?;
        let device = texture.GetDevice().context("reading a frame's GPU")?;
        let context = device
            .GetImmediateContext()
            .context("reading a frame's GPU")?;

        let mut desc = D3D11_TEXTURE2D_DESC::default();
        texture.GetDesc(&mut desc);
        let size = (desc.Width, desc.Height);
        let staging = match self.staging.take().filter(|s| s.0 == size) {
            Some((_, staging)) => staging,
            None => {
                let desc = D3D11_TEXTURE2D_DESC {
                    ArraySize: 1,
                    Usage: D3D11_USAGE_STAGING,
                    BindFlags: 0,
                    CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
                    MiscFlags: 0,
                    ..desc
                };
                let mut staging = None;
                device
                    .CreateTexture2D(&desc, None, Some(&mut staging))
                    .context("creating a staging texture")?;
                staging.ok_or(DecodeError::InvalidData("no staging texture"))?
            }
        };
        context.CopySubresourceRegion(&staging, 0, 0, 0, 0, &texture, index, None);
        let mut map = D3D11_MAPPED_SUBRESOURCE::default();
        context
            .Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut map))
            .context("mapping a frame")?;
        let stride = map.RowPitch as usize;
        // SAFETY: mapped NV12 has the luma rows and then half as many of chroma.
        let len = stride * (desc.Height as usize * 3 / 2);
        let picture = convert(map.pData.cast(), len, stride, &self.layout);
        context.Unmap(&staging, 0);
        self.staging = Some((size, staging));
        picture
    }

    fn reset(&mut self) -> WinResult<()> {
        self.awaiting_keyframe = true;
        self.pending.clear();
        unsafe { self.transform.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0) }
    }

    /// Resets after `error`, which matters more than a failure to do so.
    fn fail(&mut self, error: DecodeError) -> DecodeError {
        let _ = self.reset();
        error
    }
}

impl VideoDecoder for MfDecoder {
    fn backend_name(&self) -> &'static str {
        if self.hardware {
            "Media Foundation (D3D11)"
        } else {
            "Media Foundation (software)"
        }
    }

    fn decode(
        &mut self,
        annex_b: &[u8],
        timestamp_us: u64,
        display_gen: u32,
        is_keyframe: bool,
    ) -> Result<Option<DecodedFrame>, DecodeError> {
        if self.awaiting_keyframe && !is_keyframe {
            return Err(DecodeError::AwaitingKeyframe);
        }
        if nal_units(annex_b).next().is_none() {
            return Err(self.fail(DecodeError::InvalidData("no NAL units")));
        }
        self.awaiting_keyframe = false;
        let annex_b = &*match self.codec {
            Codec::H264 => without_reordering(annex_b),
            Codec::Hevc => Cow::Borrowed(annex_b),
        };
        self.pending
            .push_back((self.next_id, timestamp_us, display_gen));
        let result = self
            .decode_unit(annex_b)
            .and_then(|sample| sample.map(|sample| self.read_frame(&sample)).transpose());
        self.next_id += 1;
        result.map_err(|error| self.fail(error))
    }

    fn flush(&mut self) -> Result<(), DecodeError> {
        self.reset().context("flushing the decoder")
    }
}

/// Has every SPS in `annex_b` say that pictures come in the order they are shown, as all that Iris
/// hosts send do.
///
/// Where an SPS leaves that open, as those of other systems' encoders may, the decoder holds every
/// picture back until later ones arrive, in spite of `MF_LOW_LATENCY`.
fn without_reordering(annex_b: &[u8]) -> Cow<'_, [u8]> {
    if !nal_units(annex_b).any(|nal| nal.unit_type == NalUnitType::Sps) {
        return Cow::Borrowed(annex_b);
    }
    let mut out = Vec::with_capacity(annex_b.len() + 64);
    for nal in nal_units(annex_b) {
        let changed = match nal.unit_type {
            NalUnitType::Sps => sps_without_reordering(nal.data),
            _ => None,
        };
        out.extend_from_slice(&[0, 0, 0, 1]);
        out.extend_from_slice(changed.as_deref().unwrap_or(nal.data));
    }
    Cow::Owned(out)
}

/// Replaces the optional last part of an SPS, the VUI, with one that has only the limits on
/// reordering. The rest of it is about colours and timing, which this decoder doesn't go by.
/// `None` if the SPS rules out reordering anyway, or has parts that Iris hosts don't use.
fn sps_without_reordering(sps: &[u8]) -> Option<Vec<u8>> {
    let mut bits = Bits::new(sps);
    let profile = bits.take(16)? & 0xff;
    bits.take(16)?; // constraints and level
    bits.golomb()?; // id
    if !matches!(profile, 66 | 77 | 88) {
        // Only 4:2:0 without scaling lists.
        if bits.golomb()? != 1 {
            return None;
        }
        bits.golomb()?; // luma depth
        bits.golomb()?; // chroma depth
        if bits.take(2)? != 0 {
            return None;
        }
    }
    bits.golomb()?; // frame number length
                    // The other types of picture order are the decoding order, or as good as never used.
    if bits.golomb()? != 0 {
        return None;
    }
    bits.golomb()?; // picture order length
    let references = bits.golomb()?;
    bits.take(1)?; // gaps
    bits.golomb()?; // width
    bits.golomb()?; // height
    if bits.take(1)? == 0 {
        bits.take(1)?; // fields
    }
    bits.take(1)?; // direct 8x8
    if bits.take(1)? == 1 {
        for _ in 0..4 {
            bits.golomb()?; // cropping
        }
    }

    let mut out = bits.0;
    out.truncate(bits.1);
    out.push(true); // a VUI follows
    out.extend([false; 8]); // without all that comes before the limits
    out.extend([true; 2]); // the limits, and vectors may point outside the picture
    for value in [0, 0, 16, 16] {
        push_golomb(&mut out, value); // sizes and vector lengths, as when they are left out
    }
    push_golomb(&mut out, 0); // pictures to reorder
    push_golomb(&mut out, references); // pictures to keep
    out.push(true);
    out.resize(out.len().next_multiple_of(8), false);

    let mut sps = Vec::with_capacity(out.len() / 8 + 4);
    for byte in out.as_chunks::<8>().0 {
        let byte = byte.iter().fold(0, |byte, &bit| byte << 1 | u8::from(bit));
        // Or it would look like a start code.
        if sps.ends_with(&[0, 0]) && byte <= 3 {
            sps.push(3);
        }
        sps.push(byte);
    }
    Some(sps)
}

/// Appends what [`Bits::golomb`] reads.
fn push_golomb(bits: &mut Vec<bool>, value: u32) {
    let value = u64::from(value) + 1;
    let len = value.ilog2();
    bits.extend((0..len).map(|_| false));
    bits.extend((0..=len).rev().map(|i| value >> i & 1 == 1));
}

/// The HEVC decoder that Windows ranks first. Only synchronous ones, as `MfDecoder` drives them;
/// those still decode on the GPU.
unsafe fn hevc_transform() -> Result<IMFTransform, DecodeError> {
    let input = MFT_REGISTER_TYPE_INFO {
        guidMajorType: MFMediaType_Video,
        guidSubtype: MFVideoFormat_HEVC,
    };
    let (mut found, mut count) = (std::ptr::null_mut(), 0);
    MFTEnumEx(
        MFT_CATEGORY_VIDEO_DECODER,
        MFT_ENUM_FLAG_SYNCMFT | MFT_ENUM_FLAG_SORTANDFILTER,
        Some(&input),
        None,
        &mut found,
        &mut count,
    )
    .context("looking for an HEVC decoder")?;
    // Takes every entry, so that all are released, and then frees the array itself.
    let decoders: Vec<Option<IMFActivate>> =
        (0..count as usize).map(|i| found.add(i).read()).collect();
    CoTaskMemFree(Some(found.cast_const().cast()));
    decoders
        .into_iter()
        .flatten()
        .next()
        .ok_or(DecodeError::NoDecoder)?
        .ActivateObject()
        .context("creating the HEVC decoder")
}

/// Lets the decoder use a GPU's video engine: the discrete one's, which has more memory of its own
/// and is several times faster, if there is one. Returns whether GPUI draws with the same one, which
/// is the first.
unsafe fn attach_gpu(transform: &IMFTransform, codec: Codec) -> WinResult<bool> {
    let factory: IDXGIFactory1 = CreateDXGIFactory1()?;
    let memory = |a: &IDXGIAdapter1| a.GetDesc1().map_or(0, |d| d.DedicatedVideoMemory);
    // The first of those with the most, so the default one if they are equal.
    let (index, adapter) = (0..)
        .map_while(|i| Some((i, factory.EnumAdapters1(i).ok()?)))
        .min_by_key(|(_, a)| Reverse(memory(a)))
        .ok_or(E_UNEXPECTED)?;
    let mut device: Option<ID3D11Device> = None;
    D3D11CreateDevice(
        &adapter,
        D3D_DRIVER_TYPE_UNKNOWN,
        HMODULE::default(),
        D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
        None,
        D3D11_SDK_VERSION,
        Some(&mut device),
        None,
        None,
    )?;
    let device = device.ok_or(E_UNEXPECTED)?;
    // With a GPU that can't, the decoder would quietly use software.
    if codec == Codec::Hevc
        && !device
            .cast::<ID3D11VideoDevice>()?
            .CheckVideoDecoderFormat(&D3D11_DECODER_PROFILE_HEVC_VLD_MAIN, DXGI_FORMAT_NV12)?
            .as_bool()
    {
        return Err(MF_E_UNSUPPORTED_D3D_TYPE.into());
    }
    // The decoder calls it from its own threads.
    let _ = device
        .cast::<ID3D11Multithread>()?
        .SetMultithreadProtected(true);

    let (mut token, mut manager) = (0, None);
    MFCreateDXGIDeviceManager(&mut token, &mut manager)?;
    let manager = manager.ok_or(E_UNEXPECTED)?;
    manager.ResetDevice(&device, token)?;
    // The transform takes its own reference.
    transform.ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, manager.as_raw() as usize)?;
    Ok(index == 0)
}

/// The decoder's texture, which has several frames, and which of them this is.
unsafe fn frame_texture(buffer: &IMFDXGIBuffer) -> Result<(ID3D11Texture2D, u32), DecodeError> {
    let mut texture: Option<ID3D11Texture2D> = None;
    buffer
        .GetResource(&ID3D11Texture2D::IID, (&raw mut texture).cast())
        .context("reading a frame's texture")?;
    let texture = texture.ok_or(DecodeError::InvalidData("a frame without a texture"))?;
    let index = buffer
        .GetSubresourceIndex()
        .context("reading a frame's index")?;
    Ok((texture, index))
}

unsafe fn memory_sample(len: usize) -> WinResult<IMFSample> {
    let sample = MFCreateSample()?;
    let len = u32::try_from(len).map_err(|_| E_UNEXPECTED)?;
    sample.AddBuffer(&MFCreateMemoryBuffer(len)?)?;
    Ok(sample)
}

unsafe fn read_layout(output: &IMFMediaType) -> WinResult<OutputLayout> {
    let size = output.GetUINT64(&MF_MT_FRAME_SIZE)?;
    let (width, height) = ((size >> 32) as usize, size as u32 as usize);
    let mut layout = OutputLayout {
        coded_height: height,
        // A signed stride in a u32, but NV12 is never bottom-up.
        stride: output
            .GetUINT32(&MF_MT_DEFAULT_STRIDE)
            .map_or(width, |s| s as usize),
        x: 0,
        y: 0,
        width,
        height,
    };
    let mut area = MFVideoArea::default();
    let bytes =
        std::slice::from_raw_parts_mut((&raw mut area).cast::<u8>(), size_of::<MFVideoArea>());
    // Absent when the whole picture is visible.
    if output
        .GetBlob(&MF_MT_MINIMUM_DISPLAY_APERTURE, bytes, None)
        .is_ok()
    {
        // Chroma covers pixel pairs, so an odd origin rounds down.
        layout.x = area.OffsetX.value.max(0) as usize & !1;
        layout.y = area.OffsetY.value.max(0) as usize & !1;
        layout.width = area.Area.cx.max(0) as usize;
        layout.height = area.Area.cy.max(0) as usize;
    }
    if layout.x + layout.width > width || layout.y + layout.height > height {
        return Err(MF_E_INVALIDMEDIATYPE.into());
    }
    Ok(layout)
}

/// Copies the visible part of `len` bytes of NV12 out as BGRA.
///
/// # Safety
/// `start` points to that many readable bytes.
unsafe fn convert(
    start: *const u8,
    len: usize,
    stride: usize,
    layout: &OutputLayout,
) -> Result<Vec<u8>, DecodeError> {
    let data = std::slice::from_raw_parts(start, len);
    nv12_picture(data, stride, layout).ok_or(DecodeError::InvalidData("frame is too small"))
}

/// Crops and converts a whole NV12 buffer. `None` if it is too small for `layout`.
fn nv12_picture(data: &[u8], stride: usize, layout: &OutputLayout) -> Option<Vec<u8>> {
    // Chroma follows all the luma rows, and drivers may allocate more than the picture has.
    let rows = (data.len() / stride.max(1) * 2 / 3).max(layout.coded_height);
    let y = data.get(layout.y * stride + layout.x..)?;
    let uv = data.get((rows + layout.y / 2) * stride + layout.x..)?;
    nv12_to_bgra(y, stride, uv, stride, layout.width, layout.height)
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

/// Converts NV12 (BT.601 limited range, as the Iris host encodes) to opaque BGRA8 with no row
/// padding. `None` if a plane is too small.
pub fn nv12_to_bgra(
    y: &[u8],
    y_stride: usize,
    uv: &[u8],
    uv_stride: usize,
    width: usize,
    height: usize,
) -> Option<Vec<u8>> {
    let y = whole_rows(y, y_stride, width, height)?;
    let uv = whole_rows(uv, uv_stride, width.next_multiple_of(2), height.div_ceil(2))?;
    let nv12 = YuvBiPlanarImage {
        y_plane: &y,
        y_stride: y_stride.try_into().ok()?,
        uv_plane: &uv,
        uv_stride: uv_stride.try_into().ok()?,
        width: width.try_into().ok()?,
        height: height.try_into().ok()?,
    };
    let row = width.checked_mul(4)?;
    let mut out = vec![0; row.checked_mul(height)?];
    yuv_nv12_to_bgra(
        &nv12,
        &mut out,
        row.try_into().ok()?,
        YuvRange::Limited,
        YuvStandardMatrix::Bt601,
        YuvConversionMode::Balanced,
    )
    .ok()?;
    Some(out)
}

#[cfg(test)]
mod tests {
    use windows::Win32::System::Threading::{
        GetCurrentProcess, GetProcessAffinityMask, SetProcessAffinityMask,
    };

    use super::*;

    #[test]
    fn converts_reference_colours() {
        // BT.601 limited-range Y, U, V and the BGR they stand for.
        for (yuv, bgr) in [
            ([16, 128, 128], [0, 0, 0]),
            ([235, 128, 128], [255, 255, 255]),
            ([126, 128, 128], [128, 128, 128]),
            ([81, 90, 240], [0, 0, 255]),
            ([145, 54, 34], [0, 255, 0]),
            ([41, 240, 110], [255, 0, 0]),
            // Beyond the limited range: clamps.
            ([255, 128, 128], [255, 255, 255]),
            ([0, 128, 128], [0, 0, 0]),
        ] {
            let [y, u, v] = yuv;
            let out = nv12_to_bgra(&[y; 4], 2, &[u, v], 2, 2, 2).expect("planes fit");
            for pixel in out.as_chunks::<4>().0 {
                for (got, want) in pixel.iter().zip(bgr) {
                    assert!(got.abs_diff(want) <= 2, "{yuv:?}: {pixel:?}, want {bgr:?}");
                }
                assert_eq!(pixel[3], 255);
            }
        }
    }

    #[test]
    fn conversion_skips_row_padding_and_handles_odd_sizes() {
        let y = [16, 235, 16, 99, 235, 16, 235, 99, 16, 16, 235];
        let uv = [128, 128, 128, 128, 0, 0, 128, 128, 128, 128];
        let out = nv12_to_bgra(&y, 4, &uv, 6, 3, 3).expect("planes fit");
        let blue: Vec<u8> = out.iter().step_by(4).copied().collect();
        assert_eq!(blue, [0, 255, 0, 255, 0, 255, 0, 0, 255]);
    }

    #[test]
    fn conversion_lines_up_rows_across_bands() {
        // Each luma row and each chroma row has its own level.
        let (width, height) = (2, 21);
        let y: Vec<u8> = (0..height).flat_map(|row| [60 + row as u8; 2]).collect();
        let uv: Vec<u8> = (0..11).flat_map(|row| [128, 100 + row * 5]).collect();
        let whole = nv12_to_bgra(&y, 2, &uv, 2, width, height).expect("planes fit");
        for row in 0..height {
            let pair = nv12_to_bgra(&y[row * 2..], 2, &uv[row / 2 * 2..], 2, width, 1);
            assert_eq!(Some(&whole[row * 8..][..8]), pair.as_deref(), "row {row}");
        }
    }

    #[test]
    fn conversion_rejects_short_planes() {
        assert!(nv12_to_bgra(&[0; 3], 2, &[0; 2], 2, 2, 2).is_none());
        assert!(nv12_to_bgra(&[0; 4], 2, &[0; 1], 2, 2, 2).is_none());
        assert!(nv12_to_bgra(&[0; 4], 1, &[0; 2], 2, 2, 2).is_none());
        assert!(nv12_to_bgra(&[], 0, &[], 0, 0, 0).is_none());
    }

    #[test]
    fn software_fallback_decodes() {
        let mut decoder = MfDecoder::open(Codec::H264, false).expect("Windows ships this decoder");
        let unit = include_bytes!("../tests/fixtures/320x180.h264");
        // The whole clip as one unit: only its newest picture comes back.
        let frame = decoder.decode(unit, 7, 1, true).expect("decodes");
        assert!(frame.is_some_and(|f| (f.width, f.height) == (320, 180)));
    }

    /// The SPS allows reordering: Microsoft's decoder alone would hold every picture back.
    #[test]
    fn pictures_come_at_once_where_the_sps_allows_reordering() {
        let clip = include_bytes!("../tests/fixtures/reordering-allowed.h264");
        let mut units: Vec<Vec<u8>> = vec![Vec::new()];
        for nal in nal_units(clip) {
            let unit = units.last_mut().expect("never empty");
            unit.extend([0, 0, 0, 1]);
            unit.extend(nal.data);
            if matches!(nal.unit_type, NalUnitType::Slice | NalUnitType::Idr) {
                units.push(Vec::new());
            }
        }
        units.pop();
        assert_eq!(units.len(), 6);
        for hardware in [true, false] {
            // Not every machine that runs this has a GPU.
            let Ok(mut decoder) = MfDecoder::open(Codec::H264, hardware) else {
                assert!(hardware, "Windows ships this decoder");
                continue;
            };
            for (i, unit) in units.iter().enumerate() {
                let frame = decoder.decode(unit, i as u64, 0, i == 0).expect("decodes");
                assert_eq!(
                    frame.map(|f| (f.timestamp_us, f.width, f.height)),
                    Some((i as u64, 320, 180)),
                    "frame {i}, hardware: {hardware}"
                );
            }
        }
    }

    #[test]
    fn sps_that_cannot_be_read_stay_as_they_are() {
        for sps in [
            &[0x67][..],
            &[0x67, 100, 0, 52],
            &[0x67, 100, 0, 52, 0, 0, 0, 0, 0],
        ] {
            assert_eq!(sps_without_reordering(sps), None);
        }
    }

    /// Runs the whole process on one core, where the decoder's threads finish late.
    struct OneCore(usize);

    impl OneCore {
        fn pin() -> Self {
            let (mut before, mut system) = (0, 0);
            unsafe {
                GetProcessAffinityMask(GetCurrentProcess(), &mut before, &mut system)
                    .expect("reads the affinity");
                SetProcessAffinityMask(GetCurrentProcess(), before.isolate_lowest_one())
                    .expect("pins to a core");
            }
            Self(before)
        }
    }

    impl Drop for OneCore {
        fn drop(&mut self) {
            let _ = unsafe { SetProcessAffinityMask(GetCurrentProcess(), self.0) };
        }
    }

    #[test]
    fn software_fallback_has_no_delay_after_flushes_and_errors() {
        let clip = include_bytes!("../tests/fixtures/320x180.h264");
        let mut starts: Vec<_> = (0..clip.len())
            .filter(|&i| clip[i..].starts_with(&[0, 0, 0, 1, 9]))
            .collect();
        starts.push(clip.len());
        let units: Vec<_> = starts.windows(2).map(|w| &clip[w[0]..w[1]]).collect();
        let play = |decoder: &mut MfDecoder, step: &str| {
            for (i, unit) in units.iter().enumerate() {
                let frame = decoder.decode(unit, i as u64, 0, i == 0).expect("decodes");
                assert_eq!(
                    frame.map(|f| f.timestamp_us),
                    Some(i as u64),
                    "{step}, frame {i}"
                );
            }
        };
        let awaits_keyframe = |decoder: &mut MfDecoder| {
            let result = decoder.decode(units[1], 0, 0, false);
            assert!(matches!(result, Err(DecodeError::AwaitingKeyframe)));
        };

        let _one_core = OneCore::pin();
        let mut decoder = MfDecoder::open(Codec::H264, false).expect("Windows ships this decoder");
        awaits_keyframe(&mut decoder);
        play(&mut decoder, "at the start");
        decoder.flush().expect("flushes");
        awaits_keyframe(&mut decoder);
        play(&mut decoder, "after a flush");
        assert!(decoder.decode(b"not H.264", 0, 0, false).is_err());
        awaits_keyframe(&mut decoder);
        play(&mut decoder, "after an error");
        // A keyframe whose slice is garbage.
        let _ = decoder.decode(&[0, 0, 0, 1, 0x65, 1, 2, 3, 4, 5], 0, 0, true);
        play(&mut decoder, "after a damaged keyframe");
    }
}
