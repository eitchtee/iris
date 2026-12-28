//! Client-side media for Iris: H.264 and HEVC decoding on the platform's own decoder, and low-latency
//! audio output.

pub mod audio;
pub mod h264;
pub mod hevc;
#[cfg(target_os = "macos")]
pub mod mac_vt;
pub mod video;
#[cfg(target_os = "windows")]
pub mod win_mf;
#[cfg(target_os = "windows")]
mod win_shared;

pub use audio::{AudioError, AudioPlayer, AudioRingBuffer};
#[cfg(target_os = "macos")]
pub use mac_vt::RetainedCvPixelBuffer;
pub use video::{
    create_decoder, create_default_decoder, hevc_decode_available, Codec, DecodeError,
    DecodedFrame, FrameBuffer, StubDecoder, VideoDecoder,
};
#[cfg(target_os = "windows")]
pub use win_shared::SharedPicture;
