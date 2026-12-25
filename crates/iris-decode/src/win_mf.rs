//! H.264 decoding with Windows' Media Foundation decoder, on the GPU where there is one.

use std::collections::VecDeque;
use std::mem::ManuallyDrop;

use windows::core::{Interface, Result as WinResult};
use windows::Win32::Foundation::{E_UNEXPECTED, HMODULE};
use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_HARDWARE;
use windows::Win32::Graphics::Direct3D11::{
    D3D11CreateDevice, ID3D11Device, ID3D11Multithread, D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
    D3D11_SDK_VERSION,
};
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::{
    CoCreateInstance, CoDecrementMTAUsage, CoIncrementMTAUsage, CLSCTX_INPROC_SERVER,
    CO_MTA_USAGE_COOKIE,
};

use crate::video::{DecodeError, DecodedFrame, FrameBuffer, VideoDecoder};

/// Enough to convert 4K in time for 60 fps.
const CONVERT_THREADS: usize = 4;

/// Names the step that failed.
trait Context<T> {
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
#[derive(Debug, Clone, Copy, Default)]
struct OutputLayout {
    /// Rows in the buffer, which has whole macroblocks: 1088 for 1080p.
    coded_height: usize,
    /// Bytes per row in buffers that do not say themselves.
    stride: usize,
    /// The visible part.
    x: usize,
    y: usize,
    width: usize,
    height: usize,
}

pub struct MfDecoder {
    transform: IMFTransform,
    hardware: bool,
    layout: OutputLayout,
    awaiting_keyframe: bool,
    /// Sample time of the next input. A counter, so that repeated host timestamps stay distinct.
    next_id: i64,
    /// Sample time, `timestamp_us` and `display_gen` of the inputs with no picture yet.
    pending: VecDeque<(i64, u64, u32)>,
    // Last, so that it outlives the transform.
    _session: MfSession,
}

// SAFETY: the decoder MFT and the Media Foundation objects it hands out are free-threaded, and
// `MfSession` keeps the multithreaded apartment alive. `&mut self` rules out concurrent calls.
unsafe impl Send for MfDecoder {}

impl MfDecoder {
    /// Decodes on the GPU, or in software if there is no usable one.
    pub fn new() -> Result<Self, DecodeError> {
        Self::open(true).or_else(|error| {
            tracing::warn!(%error, "no GPU H.264 decoding, using software");
            Self::open(false)
        })
    }

    fn open(hardware: bool) -> Result<Self, DecodeError> {
        let session = MfSession::start()?;
        unsafe {
            let transform: IMFTransform =
                CoCreateInstance(&CLSID_MSH264DecoderMFT, None, CLSCTX_INPROC_SERVER)
                    .context("creating the H.264 decoder")?;
            transform
                .GetAttributes()
                .and_then(|a| a.SetUINT32(&MF_LOW_LATENCY, 1))
                .context("enabling low latency")?;
            if hardware {
                attach_gpu(&transform).context("attaching the GPU")?;
            }

            let input = MFCreateMediaType().context("MFCreateMediaType")?;
            input
                .SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)
                .and_then(|()| input.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_H264))
                .and_then(|()| transform.SetInputType(0, &input, 0))
                .context("setting the input type")?;

            let mut decoder = Self {
                transform,
                hardware,
                layout: OutputLayout::default(),
                awaiting_keyframe: true,
                next_id: 0,
                pending: VecDeque::new(),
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
        let mut newest = None;
        while let Some(sample) = self.next_output()? {
            newest = Some(sample);
        }
        Ok(newest)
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
        let data = read_picture(sample, &self.layout)?;
        Ok(DecodedFrame {
            width: width as u32,
            height: height as u32,
            timestamp_us,
            display_gen,
            buffer: FrameBuffer::BgraCpu {
                data: data.into(),
                stride: width as u32 * 4,
            },
        })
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
        if crate::h264::nal_units(annex_b).next().is_none() {
            return Err(self.fail(DecodeError::InvalidData("no NAL units")));
        }
        self.awaiting_keyframe = false;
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

/// Lets the decoder use the default GPU's video engine.
unsafe fn attach_gpu(transform: &IMFTransform) -> WinResult<()> {
    let mut device: Option<ID3D11Device> = None;
    D3D11CreateDevice(
        None,
        D3D_DRIVER_TYPE_HARDWARE,
        HMODULE::default(),
        D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
        None,
        D3D11_SDK_VERSION,
        Some(&mut device),
        None,
        None,
    )?;
    let device = device.ok_or(E_UNEXPECTED)?;
    // The decoder calls it from its own threads.
    let _ = device
        .cast::<ID3D11Multithread>()?
        .SetMultithreadProtected(true);

    let (mut token, mut manager) = (0, None);
    MFCreateDXGIDeviceManager(&mut token, &mut manager)?;
    let manager = manager.ok_or(E_UNEXPECTED)?;
    manager.ResetDevice(&device, token)?;
    // The transform takes its own reference.
    transform.ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, manager.as_raw() as usize)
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

/// Copies the visible part of an NV12 sample out as BGRA.
fn read_picture(sample: &IMFSample, layout: &OutputLayout) -> Result<Vec<u8>, DecodeError> {
    let convert = |start: *const u8, len: u32, stride: usize| {
        // SAFETY: the caller holds the lock on these `len` bytes.
        let data = unsafe { std::slice::from_raw_parts(start, len as usize) };
        nv12_picture(data, stride, layout).ok_or(DecodeError::InvalidData("frame is too small"))
    };
    unsafe {
        let buffer = sample.GetBufferByIndex(0).context("reading a frame")?;
        let mut len = 0;
        // GPU frames have the driver's own stride.
        if let Ok(buffer) = buffer.cast::<IMF2DBuffer2>() {
            let (mut row0, mut start, mut pitch) = (std::ptr::null_mut(), std::ptr::null_mut(), 0);
            buffer
                .Lock2DSize(
                    MF2DBuffer_LockFlags_Read,
                    &mut row0,
                    &mut pitch,
                    &mut start,
                    &mut len,
                )
                .context("locking a frame")?;
            let picture = convert(start, len, pitch.max(0) as usize);
            buffer.Unlock2D().context("unlocking a frame")?;
            picture
        } else {
            let mut start = std::ptr::null_mut();
            buffer
                .Lock(&mut start, None, Some(&mut len))
                .context("locking a frame")?;
            let picture = convert(start, len, layout.stride);
            buffer.Unlock().context("unlocking a frame")?;
            picture
        }
    }
}

/// Crops and converts a whole NV12 buffer. `None` if it is too small for `layout`.
fn nv12_picture(data: &[u8], stride: usize, layout: &OutputLayout) -> Option<Vec<u8>> {
    // Chroma follows all the luma rows, and drivers may allocate more than the picture has.
    let rows = (data.len() / stride.max(1) * 2 / 3).max(layout.coded_height);
    let y = data.get(layout.y * stride + layout.x..)?;
    let uv = data.get((rows + layout.y / 2) * stride + layout.x..)?;
    nv12_to_bgra(y, stride, uv, stride, layout.width, layout.height)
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
    // The last row may end without padding.
    let fits = |plane: &[u8], stride: usize, row: usize, rows: usize| {
        stride >= row
            && stride
                .checked_mul(rows.saturating_sub(1))
                .and_then(|n| n.checked_add(row))
                .is_some_and(|need| plane.len() >= need)
    };
    let uv_row = width.div_ceil(2) * 2;
    if width == 0
        || height == 0
        || !fits(y, y_stride, width, height)
        || !fits(uv, uv_stride, uv_row, height.div_ceil(2))
    {
        return None;
    }

    let mut out = vec![0; width.checked_mul(height)?.checked_mul(4)?];
    // Even, so that no two bands share a chroma row.
    let band_rows = height.div_ceil(CONVERT_THREADS).next_multiple_of(2);
    std::thread::scope(|scope| {
        let mut bands = out.chunks_mut(band_rows * width * 4).enumerate();
        let first = bands.next();
        for (i, band) in bands {
            let (y, uv) = (
                &y[i * band_rows * y_stride..],
                &uv[i * band_rows / 2 * uv_stride..],
            );
            scope.spawn(move || convert_band(y, y_stride, uv, uv_stride, width, band));
        }
        if let Some((_, band)) = first {
            convert_band(y, y_stride, uv, uv_stride, width, band);
        }
    });
    Some(out)
}

/// Fills `out` with whole rows of BGRA, from planes that start at its first row.
fn convert_band(
    y: &[u8],
    y_stride: usize,
    uv: &[u8],
    uv_stride: usize,
    width: usize,
    out: &mut [u8],
) {
    // What chroma adds to B, G and R, per pixel. Two rows share it, and with it spread out the
    // pixel loop is plain enough for the compiler to vectorize. The fourth entry is padding,
    // which makes that faster.
    let mut offsets = vec![[0i32; 4]; width.next_multiple_of(2)];
    for (row, line) in out.chunks_exact_mut(width * 4).enumerate() {
        if row % 2 == 0 {
            let chroma = &uv[row / 2 * uv_stride..][..offsets.len()];
            let pairs = offsets.as_chunks_mut::<2>().0;
            for (pair, &[u, v]) in pairs.iter_mut().zip(chroma.as_chunks::<2>().0) {
                let (d, e) = (u as i32 - 128, v as i32 - 128);
                *pair = [[516 * d + 128, -100 * d - 208 * e + 128, 409 * e + 128, 0]; 2];
            }
        }
        let luma = &y[row * y_stride..][..width];
        let pixels = line.as_chunks_mut::<4>().0;
        for ((pixel, &luma), [b, g, r, _]) in pixels.iter_mut().zip(luma).zip(&offsets) {
            let c = 298 * (luma as i32 - 16);
            let channel = |offset: i32| ((c + offset) >> 8).clamp(0, 255) as u32;
            let bgra = channel(*b) | channel(*g) << 8 | channel(*r) << 16 | 0xff << 24;
            *pixel = bgra.to_le_bytes();
        }
    }
}

#[cfg(test)]
mod tests {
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
        let mut decoder = MfDecoder::open(false).expect("Windows ships this decoder");
        let unit = include_bytes!("../tests/fixtures/320x180.h264");
        // The whole clip as one unit: only its newest picture comes back.
        let frame = decoder.decode(unit, 7, 1, true).expect("decodes");
        assert!(frame.is_some_and(|f| (f.width, f.height) == (320, 180)));
    }
}
