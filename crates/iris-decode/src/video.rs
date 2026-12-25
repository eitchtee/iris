//! The seam between Iris and its video decoders.

use bytes::Bytes;
use thiserror::Error;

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
}

impl FrameBuffer {
    /// The pixels of a picture `width` wide without row padding, copied to the CPU if needed.
    pub fn into_packed_bgra(self, width: u32) -> Result<Vec<u8>, DecodeError> {
        let (data, stride) = match self {
            Self::BgraCpu { data, stride } => (data, stride as usize),
            #[cfg(target_os = "macos")]
            Self::CvPixelBuffer(buffer) => return buffer.to_packed_bgra(),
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
    #[error("no H.264 decoder is available")]
    NoDecoder,
    #[error("malformed H.264: {0}")]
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

    /// Decodes one access unit: Annex B, with SPS and PPS before each keyframe.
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

/// The platform's native decoder, or [`StubDecoder`] if it has none that starts.
pub fn create_default_decoder() -> Box<dyn VideoDecoder> {
    #[cfg(target_os = "windows")]
    match crate::win_mf::MfDecoder::new() {
        Ok(decoder) => return Box::new(decoder),
        Err(error) => tracing::warn!(%error, "Media Foundation H.264 decoder unavailable"),
    }
    // Its session starts at the first keyframe, so creating it cannot fail.
    #[cfg(target_os = "macos")]
    return Box::new(crate::mac_vt::VtDecoder::default());
    #[cfg(not(target_os = "macos"))]
    Box::new(StubDecoder)
}
