//! H.264 and HEVC decoding with VideoToolbox. Pictures stay on the GPU as IOSurfaces.

use std::ffi::c_void;
use std::ptr::{null, null_mut, NonNull};

use objc2_core_foundation::{CFDictionary, CFNumber, CFRetained, CFString, CFType, Type};
use objc2_core_media::{
    kCMBlockBufferAssureMemoryNowFlag, kCMTimeInvalid, kCMVideoCodecType_HEVC, CMBlockBuffer,
    CMFormatDescription, CMSampleBuffer, CMSampleTimingInfo, CMTime,
    CMVideoFormatDescriptionCreateFromH264ParameterSets,
    CMVideoFormatDescriptionCreateFromHEVCParameterSets,
};
use objc2_core_video::{
    kCVPixelBufferIOSurfacePropertiesKey, kCVPixelBufferMetalCompatibilityKey,
    kCVPixelBufferPixelFormatTypeKey, kCVPixelFormatType_420YpCbCr8BiPlanarFullRange,
    CVImageBuffer, CVPixelBuffer, CVPixelBufferGetBaseAddressOfPlane,
    CVPixelBufferGetBytesPerRowOfPlane, CVPixelBufferGetHeight, CVPixelBufferGetHeightOfPlane,
    CVPixelBufferGetWidth, CVPixelBufferLockBaseAddress, CVPixelBufferLockFlags,
    CVPixelBufferUnlockBaseAddress,
};
use objc2_video_toolbox::{
    VTDecodeFrameFlags, VTDecodeInfoFlags, VTDecompressionOutputCallbackRecord,
    VTDecompressionSession, VTIsHardwareDecodeSupported,
};
use yuv::{yuv_nv12_to_bgra, YuvBiPlanarImage, YuvConversionMode, YuvRange, YuvStandardMatrix};

use crate::h264::{annex_b_to_avcc, extract_sps_pps};
use crate::hevc::{annex_b_to_hvcc, extract_vps_sps_pps};
use crate::video::{Codec, DecodeError, DecodedFrame, FrameBuffer, VideoDecoder};

/// A reference to a `CVPixelBuffer`, released on drop. (`CFRelease`, which `CFRetained` calls, is
/// what `CVPixelBufferRelease` does.)
#[derive(Debug, Clone)]
pub struct RetainedCvPixelBuffer(CFRetained<CVPixelBuffer>);

// SAFETY: retaining, releasing and reading a pixel buffer are thread-safe, and nothing writes to
// a decoded one.
unsafe impl Send for RetainedCvPixelBuffer {}
unsafe impl Sync for RetainedCvPixelBuffer {}

impl RetainedCvPixelBuffer {
    /// Another reference to the pixel buffer, as Metal and GPUI take it.
    pub fn pixel_buffer(&self) -> CFRetained<CVPixelBuffer> {
        self.0.clone()
    }

    pub fn width(&self) -> usize {
        CVPixelBufferGetWidth(&self.0)
    }

    pub fn height(&self) -> usize {
        CVPixelBufferGetHeight(&self.0)
    }

    /// A copy as opaque BGRA8, without row padding.
    pub(crate) fn to_packed_bgra(&self) -> Result<Vec<u8>, DecodeError> {
        let flags = CVPixelBufferLockFlags::ReadOnly;
        // SAFETY: the buffer is valid, and is unlocked below with the same flags.
        let locked = unsafe { CVPixelBufferLockBaseAddress(&self.0, flags) };
        check("CVPixelBufferLockBaseAddress", locked)?;
        let bgra = self.convert_locked();
        // SAFETY: locked above.
        unsafe { CVPixelBufferUnlockBaseAddress(&self.0, flags) };
        bgra
    }

    /// Only while the base address is locked.
    fn convert_locked(&self) -> Result<Vec<u8>, DecodeError> {
        let plane = |index| {
            let base = CVPixelBufferGetBaseAddressOfPlane(&self.0, index).cast::<u8>();
            if base.is_null() {
                return Err(DecodeError::InvalidData("a picture without pixels"));
            }
            let stride = CVPixelBufferGetBytesPerRowOfPlane(&self.0, index);
            let rows = CVPixelBufferGetHeightOfPlane(&self.0, index);
            // SAFETY: while locked, `base` points at `rows` rows of `stride` bytes.
            let data = unsafe { std::slice::from_raw_parts(base, stride * rows) };
            Ok((data, stride as u32))
        };
        let ((y_plane, y_stride), (uv_plane, uv_stride)) = (plane(0)?, plane(1)?);
        let (width, height) = (self.width(), self.height());
        let nv12 = YuvBiPlanarImage {
            y_plane,
            y_stride,
            uv_plane,
            uv_stride,
            width: width as u32,
            height: height as u32,
        };
        let mut bgra = vec![0; width * 4 * height];
        yuv_nv12_to_bgra(
            &nv12,
            &mut bgra,
            width as u32 * 4,
            YuvRange::Full,
            YuvStandardMatrix::Bt601,
            YuvConversionMode::Balanced,
        )
        .map_err(|_| DecodeError::InvalidData("a picture of an odd layout"))?;
        Ok(bgra)
    }
}

pub struct VtDecoder {
    codec: Codec,
    /// Starts at the first keyframe and is replaced when the parameter sets change.
    session: Option<Session>,
    /// Set by a flush: the session is fine, but the next frame must be a keyframe.
    flushed: bool,
}

struct Session {
    session: CFRetained<VTDecompressionSession>,
    format: CFRetained<CMFormatDescription>,
    parameter_sets: Vec<Vec<u8>>,
}

// SAFETY: VideoToolbox sessions and format descriptions may be used from any thread, and
// `&mut self` rules out concurrent calls.
unsafe impl Send for Session {}

impl Drop for Session {
    fn drop(&mut self) {
        unsafe { self.session.invalidate() }
    }
}

/// What the output callback reports for one frame.
#[derive(Default)]
struct Output {
    status: i32,
    picture: Option<RetainedCvPixelBuffer>,
}

unsafe extern "C-unwind" fn on_output(
    _session_context: *mut c_void,
    output: *mut c_void,
    status: i32,
    _info: VTDecodeInfoFlags,
    picture: *mut CVImageBuffer,
    _pts: CMTime,
    _duration: CMTime,
) {
    // SAFETY: `output` is the `Output` that `Session::decode` keeps alive until every callback
    // has run.
    if let Some(output) = unsafe { output.cast::<Output>().as_mut() } {
        output.status = status;
        output.picture = NonNull::new(picture)
            // SAFETY: VideoToolbox passes a valid picture, which we retain to keep.
            .map(|picture| RetainedCvPixelBuffer(unsafe { CFRetained::retain(picture) }));
    }
}

fn check(operation: &'static str, status: i32) -> Result<(), DecodeError> {
    match status {
        0 => Ok(()),
        status => Err(DecodeError::Platform { operation, status }),
    }
}

/// Takes ownership of what a Create function returned.
///
/// # Safety
/// `created` must be null or carry a reference that nothing else releases.
unsafe fn take<T: Type>(
    operation: &'static str,
    status: i32,
    created: *mut T,
) -> Result<CFRetained<T>, DecodeError> {
    check(operation, status)?;
    NonNull::new(created)
        .map(|created| unsafe { CFRetained::from_raw(created) })
        .ok_or(DecodeError::Platform { operation, status })
}

impl Session {
    fn new(codec: Codec, parameter_sets: &[&[u8]]) -> Result<Self, DecodeError> {
        let format = unsafe {
            let mut pointers: Vec<NonNull<u8>> = parameter_sets
                .iter()
                .map(|&set| NonNull::from(set).cast())
                .collect();
            let mut sizes: Vec<usize> = parameter_sets.iter().map(|set| set.len()).collect();
            let count = parameter_sets.len();
            let pointers = NonNull::from(&mut *pointers).cast();
            let sizes = NonNull::from(&mut *sizes).cast();
            let mut format = null();
            let out = NonNull::from(&mut format);
            let status = match codec {
                Codec::H264 => CMVideoFormatDescriptionCreateFromH264ParameterSets(
                    None, count, pointers, sizes, 4, out,
                ),
                Codec::Hevc => CMVideoFormatDescriptionCreateFromHEVCParameterSets(
                    None, count, pointers, sizes, 4, None, out,
                ),
            };
            take("reading the parameter sets", status, format.cast_mut())?
        };

        let session = unsafe {
            // The only format that GPUI paints.
            let pixel_format =
                CFNumber::new_i32(kCVPixelFormatType_420YpCbCr8BiPlanarFullRange as i32);
            let io_surface = CFDictionary::<CFString, CFType>::empty();
            let metal = objc2_core_foundation::CFBoolean::new(true);
            let attributes = CFDictionary::<CFString, CFType>::from_slices(
                &[
                    kCVPixelBufferPixelFormatTypeKey,
                    kCVPixelBufferIOSurfacePropertiesKey,
                    kCVPixelBufferMetalCompatibilityKey,
                ],
                &[pixel_format.as_ref(), io_surface.as_ref(), metal.as_ref()],
            );
            let callback = VTDecompressionOutputCallbackRecord {
                decompressionOutputCallback: Some(on_output),
                decompressionOutputRefCon: null_mut(),
            };
            let mut session = null_mut();
            let status = VTDecompressionSession::create(
                None,
                &format,
                None,
                Some(attributes.as_opaque()),
                &callback,
                NonNull::from(&mut session),
            );
            take("VTDecompressionSessionCreate", status, session)?
        };
        Ok(Self {
            session,
            format,
            parameter_sets: parameter_sets.iter().map(|set| set.to_vec()).collect(),
        })
    }

    fn decode(
        &self,
        units: &[u8],
        timestamp_us: u64,
    ) -> Result<Option<RetainedCvPixelBuffer>, DecodeError> {
        let sample = self.sample(units, timestamp_us)?;
        let mut output = Output::default();
        let status = unsafe {
            let status = self.session.decode_frame(
                &sample,
                // Without the asynchronous flag, the callback runs before this returns.
                VTDecodeFrameFlags::Frame_1xRealTimePlayback,
                (&raw mut output).cast(),
                null_mut(),
            );
            // Guarantees it, since the callback writes to our stack.
            self.session.wait_for_asynchronous_frames();
            status
        };
        check("VTDecompressionSessionDecodeFrame", status)?;
        check("decoding a frame", output.status)?;
        Ok(output.picture)
    }

    fn sample(
        &self,
        units: &[u8],
        timestamp_us: u64,
    ) -> Result<CFRetained<CMSampleBuffer>, DecodeError> {
        unsafe {
            // Core Media allocates the memory, so the sample does not borrow `units`.
            let mut block = null_mut();
            let status = CMBlockBuffer::create_with_memory_block(
                None,
                null_mut(),
                units.len(),
                None,
                null(),
                0,
                units.len(),
                kCMBlockBufferAssureMemoryNowFlag,
                NonNull::from(&mut block),
            );
            let block = take("CMBlockBufferCreateWithMemoryBlock", status, block)?;
            let status = CMBlockBuffer::replace_data_bytes(
                NonNull::from(units).cast(),
                &block,
                0,
                units.len(),
            );
            check("CMBlockBufferReplaceDataBytes", status)?;

            let timing = CMSampleTimingInfo {
                duration: kCMTimeInvalid,
                presentationTimeStamp: CMTime::new(timestamp_us as i64, 1_000_000),
                decodeTimeStamp: kCMTimeInvalid,
            };
            let mut sample = null_mut();
            let status = CMSampleBuffer::create_ready(
                None,
                Some(&block),
                Some(&self.format),
                1,
                1,
                &timing,
                1,
                &units.len(),
                NonNull::from(&mut sample),
            );
            take("CMSampleBufferCreateReady", status, sample)
        }
    }
}

/// Whether this Mac has a video engine that decodes HEVC.
pub(crate) fn hevc_decode_available() -> bool {
    // SAFETY: it only takes a codec type.
    unsafe { VTIsHardwareDecodeSupported(kCMVideoCodecType_HEVC) }
}

impl VtDecoder {
    pub fn new(codec: Codec) -> Self {
        Self {
            codec,
            session: None,
            flushed: false,
        }
    }

    fn decode_unit(
        &mut self,
        annex_b: &[u8],
        timestamp_us: u64,
        is_keyframe: bool,
    ) -> Result<Option<RetainedCvPixelBuffer>, DecodeError> {
        if is_keyframe {
            let parameter_sets = match self.codec {
                Codec::H264 => extract_sps_pps(annex_b).map(|(sps, pps)| vec![sps, pps]),
                Codec::Hevc => extract_vps_sps_pps(annex_b).map(Vec::from),
            };
            if let Some(sets) = parameter_sets {
                let current = self.session.as_ref();
                if !current.is_some_and(|s| s.parameter_sets == sets) {
                    self.session = Some(Session::new(self.codec, &sets)?);
                }
            }
        }
        let session = self
            .session
            .as_ref()
            .ok_or(DecodeError::InvalidData("keyframe without parameter sets"))?;
        let units = match self.codec {
            Codec::H264 => annex_b_to_avcc(annex_b),
            Codec::Hevc => annex_b_to_hvcc(annex_b),
        };
        if units.is_empty() {
            return Err(DecodeError::InvalidData("no picture data"));
        }
        session.decode(&units, timestamp_us)
    }
}

impl VideoDecoder for VtDecoder {
    fn backend_name(&self) -> &'static str {
        "VideoToolbox"
    }

    fn decode(
        &mut self,
        annex_b: &[u8],
        timestamp_us: u64,
        display_gen: u32,
        is_keyframe: bool,
    ) -> Result<Option<DecodedFrame>, DecodeError> {
        if !is_keyframe && (self.flushed || self.session.is_none()) {
            return Err(DecodeError::AwaitingKeyframe);
        }
        self.flushed = false;
        let picture = self
            .decode_unit(annex_b, timestamp_us, is_keyframe)
            // The session may be what broke, as after sleep, so the next keyframe starts another.
            .inspect_err(|_| self.session = None)?;
        Ok(picture.map(|picture| DecodedFrame {
            width: picture.width() as u32,
            height: picture.height() as u32,
            timestamp_us,
            display_gen,
            buffer: FrameBuffer::CvPixelBuffer(picture),
        }))
    }

    fn flush(&mut self) -> Result<(), DecodeError> {
        // Decoding is synchronous, so nothing is in progress.
        self.flushed = true;
        Ok(())
    }
}
