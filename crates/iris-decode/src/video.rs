//! The seam between Iris and its video decoders.

use bytes::Bytes;
use thiserror::Error;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Codec {
    H264,
    Hevc,
}

#[derive(Debug, Clone)]
pub struct DecodedFrame {
    pub width: u32,
    pub height: u32,
    pub timestamp_us: u64,
    pub display_gen: u32,
    pub buffer: FrameBuffer,
}

#[derive(Debug, Clone)]
pub enum FrameBuffer {
    /// Opaque BGRA8 pixels, `stride` bytes per row.
    BgraCpu { data: Bytes, stride: u32 },
    /// An IOSurface-backed picture still on the GPU: NV12, BT.601 full range.
    #[cfg(target_os = "macos")]
    CvPixelBuffer(crate::RetainedCvPixelBuffer),
    /// Still on the GPU that Windows lists first, as opaque BGRA.
    #[cfg(target_os = "windows")]
    Shared(crate::SharedPicture),
}

impl FrameBuffer {
    /// The pixels of a picture `width` wide without row padding, copied to the CPU if needed.
    pub fn into_packed_bgra(self, width: u32) -> Result<Vec<u8>, DecodeError> {
        let (data, stride) = match self {
            Self::BgraCpu { data, stride } => (data, stride as usize),
            #[cfg(target_os = "macos")]
            Self::CvPixelBuffer(buffer) => return buffer.to_packed_bgra(),
            #[cfg(target_os = "windows")]
            Self::Shared(picture) => return picture.to_packed_bgra(),
        };
        let row = width as usize * 4;
        if stride == row {
            return Ok(data.into());
        }
        Ok(data
            .chunks_exact(stride)
            .flat_map(|padded| &padded[..row])
            .copied()
            .collect())
    }
}

#[derive(Debug, Error)]
pub enum DecodeError {
    /// Nothing can be decoded until a keyframe arrives, so request one from the host.
    #[error("waiting for a keyframe")]
    AwaitingKeyframe,
    #[error("no video decoder is available")]
    NoDecoder,
    #[error("malformed video: {0}")]
    InvalidData(&'static str),
    #[error("{operation} failed with status {status:#010x}")]
    Platform {
        operation: &'static str,
        /// The `HRESULT` on Windows, the `OSStatus` on macOS.
        status: i32,
    },
}

/// A video decoder. After any error, and after [`flush`](Self::flush), it only resumes at a
/// keyframe.
pub trait VideoDecoder: Send {
    fn backend_name(&self) -> &'static str;

    /// Decodes one access unit: Annex B, with the parameter sets (SPS and PPS, and VPS for
    /// HEVC) before each keyframe.
    ///
    /// `None` means that no picture is ready. If the decoder has fallen behind and several are,
    /// only the newest is returned.
    fn decode(
        &mut self,
        annex_b: &[u8],
        timestamp_us: u64,
        display_gen: u32,
        is_keyframe: bool,
    ) -> Result<Option<DecodedFrame>, DecodeError>;

    /// Drops every frame in progress.
    fn flush(&mut self) -> Result<(), DecodeError>;
}

/// Stands in when the platform has no decoder: every frame fails with
/// [`DecodeError::NoDecoder`].
#[derive(Debug, Default)]
pub struct StubDecoder;

impl VideoDecoder for StubDecoder {
    fn backend_name(&self) -> &'static str {
        "stub"
    }

    fn decode(
        &mut self,
        _annex_b: &[u8],
        _timestamp_us: u64,
        _display_gen: u32,
        _is_keyframe: bool,
    ) -> Result<Option<DecodedFrame>, DecodeError> {
        Err(DecodeError::NoDecoder)
    }

    fn flush(&mut self) -> Result<(), DecodeError> {
        Ok(())
    }
}

/// The platform's native decoder for `codec`.
pub fn create_decoder(codec: Codec) -> Result<Box<dyn VideoDecoder>, DecodeError> {
    #[cfg(target_os = "windows")]
    return Ok(Box::new(crate::win_mf::MfDecoder::new(codec)?));
    // Its session starts at the first keyframe, so creating it cannot fail.
    #[cfg(target_os = "macos")]
    return Ok(Box::new(crate::mac_vt::VtDecoder::new(codec)));
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    {
        let _ = codec;
        Err(DecodeError::NoDecoder)
    }
}

/// The platform's native H.264 decoder, or [`StubDecoder`] if it has none that starts.
pub fn create_default_decoder() -> Box<dyn VideoDecoder> {
    create_decoder(Codec::H264).unwrap_or_else(|error| {
        tracing::warn!(%error, "H.264 decoder unavailable");
        Box::new(StubDecoder)
    })
}

/// Whether this computer decodes HEVC in hardware. On Windows it starts a decoder to find out, so keep the
/// answer.
pub fn hevc_decode_available() -> bool {
    #[cfg(target_os = "windows")]
    return crate::win_mf::MfDecoder::new(Codec::Hevc).is_ok();
    #[cfg(target_os = "macos")]
    return crate::mac_vt::hevc_decode_available();
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    false
}
