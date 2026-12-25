//! H.264 decoding with VideoToolbox. Pictures stay on the GPU as IOSurfaces.

use std::ffi::c_void;
use std::ptr::{null, null_mut, NonNull};

use bytes::Bytes;
use objc2_core_foundation::{CFDictionary, CFNumber, CFRetained, CFString, CFType, Type};
use objc2_core_media::{
    kCMBlockBufferAssureMemoryNowFlag, kCMTimeInvalid, CMBlockBuffer, CMFormatDescription,
    CMSampleBuffer, CMSampleTimingInfo, CMTime,
    CMVideoFormatDescriptionCreateFromH264ParameterSets,
};
use objc2_core_video::{
    kCVPixelBufferIOSurfacePropertiesKey, kCVPixelBufferMetalCompatibilityKey,
    kCVPixelBufferPixelFormatTypeKey, kCVPixelFormatType_32BGRA, CVImageBuffer, CVPixelBuffer,
    CVPixelBufferGetBaseAddress, CVPixelBufferGetBytesPerRow, CVPixelBufferGetHeight,
    CVPixelBufferGetWidth, CVPixelBufferLockBaseAddress, CVPixelBufferLockFlags,
    CVPixelBufferUnlockBaseAddress,
};
use objc2_video_toolbox::{
    VTDecodeFrameFlags, VTDecodeInfoFlags, VTDecompressionOutputCallbackRecord,
    VTDecompressionSession,
};

use crate::h264::{annex_b_to_avcc, extract_sps_pps};
use crate::video::{DecodeError, DecodedFrame, FrameBuffer, VideoDecoder};

/// A reference to a `CVPixelBuffer`, released on drop. (`CFRelease`, which `CFRetained` calls, is
/// what `CVPixelBufferRelease` does.)
#[derive(Debug, Clone)]
pub struct RetainedCvPixelBuffer(CFRetained<CVPixelBuffer>);

// SAFETY: retaining, releasing and reading a pixel buffer are thread-safe, and nothing writes to
// a decoded one.
unsafe impl Send for RetainedCvPixelBuffer {}
unsafe impl Sync for RetainedCvPixelBuffer {}

impl RetainedCvPixelBuffer {
    /// The `CVPixelBufferRef`, valid while `self` is alive. Retain it to keep it longer.
    pub fn as_ptr(&self) -> *mut c_void {
        CFRetained::as_ptr(&self.0).as_ptr().cast()
    }

    pub fn width(&self) -> usize {
        CVPixelBufferGetWidth(&self.0)
    }

    pub fn height(&self) -> usize {
        CVPixelBufferGetHeight(&self.0)
    }

    /// The BGRA rows and the bytes from one to the next.
    pub(crate) fn copy_bgra(&self) -> Result<(Bytes, usize), DecodeError> {
        let flags = CVPixelBufferLockFlags::ReadOnly;
        // SAFETY: the buffer is valid, and is unlocked below with the same flags.
        let locked = unsafe { CVPixelBufferLockBaseAddress(&self.0, flags) };
        check("CVPixelBufferLockBaseAddress", locked)?;
        let stride = CVPixelBufferGetBytesPerRow(&self.0);
        let base = CVPixelBufferGetBaseAddress(&self.0).cast::<u8>();
        let data = if base.is_null() {
            Err(DecodeError::InvalidData("a picture without pixels"))
        } else {
            // SAFETY: while locked, `base` points at `height` rows of `stride` bytes.
            let rows = unsafe { std::slice::from_raw_parts(base, stride * self.height()) };
            Ok(Bytes::copy_from_slice(rows))
        };
        // SAFETY: locked above.
        unsafe { CVPixelBufferUnlockBaseAddress(&self.0, flags) };
        Ok((data?, stride))
    }
}

#[derive(Default)]
pub struct VtDecoder {
    /// Starts at the first keyframe and is replaced when the parameter sets change.
    session: Option<Session>,
    /// Set by a flush: the session is fine, but the next frame must be a keyframe.
    flushed: bool,
}

struct Session {
    session: CFRetained<VTDecompressionSession>,
    format: CFRetained<CMFormatDescription>,
    sps: Vec<u8>,
    pps: Vec<u8>,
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
    fn new(sps: &[u8], pps: &[u8]) -> Result<Self, DecodeError> {
        let format = unsafe {
            let mut pointers = [NonNull::from(sps).cast::<u8>(), NonNull::from(pps).cast()];
            let mut sizes = [sps.len(), pps.len()];
            let mut format = null();
            let status = CMVideoFormatDescriptionCreateFromH264ParameterSets(
                None,
                pointers.len(),
                NonNull::from(&mut pointers).cast(),
                NonNull::from(&mut sizes).cast(),
                4,
                NonNull::from(&mut format),
            );
            take("reading SPS and PPS", status, format.cast_mut())?
        };

        let session = unsafe {
            let pixel_format = CFNumber::new_i32(kCVPixelFormatType_32BGRA as i32);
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
            sps: sps.to_vec(),
            pps: pps.to_vec(),
        })
    }

    fn decode(
        &self,
        avcc: &[u8],
        timestamp_us: u64,
    ) -> Result<Option<RetainedCvPixelBuffer>, DecodeError> {
        let sample = self.sample(avcc, timestamp_us)?;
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
        avcc: &[u8],
        timestamp_us: u64,
    ) -> Result<CFRetained<CMSampleBuffer>, DecodeError> {
        unsafe {
            // Core Media allocates the memory, so the sample does not borrow `avcc`.
            let mut block = null_mut();
            let status = CMBlockBuffer::create_with_memory_block(
                None,
                null_mut(),
                avcc.len(),
                None,
                null(),
                0,
                avcc.len(),
                kCMBlockBufferAssureMemoryNowFlag,
                NonNull::from(&mut block),
            );
            let block = take("CMBlockBufferCreateWithMemoryBlock", status, block)?;
            let status = CMBlockBuffer::replace_data_bytes(
                NonNull::from(avcc).cast(),
                &block,
                0,
                avcc.len(),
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
                &avcc.len(),
                NonNull::from(&mut sample),
            );
            take("CMSampleBufferCreateReady", status, sample)
        }
    }
}

impl VtDecoder {
    fn decode_unit(
        &mut self,
        annex_b: &[u8],
        timestamp_us: u64,
        is_keyframe: bool,
    ) -> Result<Option<RetainedCvPixelBuffer>, DecodeError> {
        if is_keyframe {
            if let Some((sps, pps)) = extract_sps_pps(annex_b) {
                let current = self.session.as_ref();
                if !current.is_some_and(|s| s.sps == sps && s.pps == pps) {
                    self.session = Some(Session::new(sps, pps)?);
                }
            }
        }
        let session = self
            .session
            .as_ref()
            .ok_or(DecodeError::InvalidData("keyframe without SPS and PPS"))?;
        let avcc = annex_b_to_avcc(annex_b);
        if avcc.is_empty() {
            return Err(DecodeError::InvalidData("no picture data"));
        }
        session.decode(&avcc, timestamp_us)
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
