//! Video through the platform's H.264 and HEVC decoders.

use std::sync::{Arc, OnceLock};

use iris_decode::{create_decoder, Codec, DecodeError, VideoDecoder};
use iris_proto::{frame::BinaryFrame, protocol::VideoCodec};

use crate::integration::{DecodedFrame, DecoderFactory, FrameReceiver, VideoError};
use crate::state::codec_label;

/// Whether this computer decodes HEVC. Looks only once, because that starts a decoder.
pub fn hevc_decode_available() -> bool {
    static AVAILABLE: OnceLock<bool> = OnceLock::new();
    *AVAILABLE.get_or_init(iris_decode::hevc_decode_available)
}

pub fn factory() -> DecoderFactory {
    Arc::new(|| Ok(Box::new(PlatformDecoder::default())))
}

/// Has a decoder for the codec of the last frame.
#[derive(Default)]
struct PlatformDecoder(Option<Current>);

struct Current {
    codec: VideoCodec,
    /// One that does not start is not tried again until the codec changes.
    decoder: Result<Box<dyn VideoDecoder>, DecodeError>,
}

impl PlatformDecoder {
    /// Decodes `frame` and turns the picture, if one is ready, into what `convert` makes of it.
    fn decode<T>(
        &mut self,
        frame: BinaryFrame,
        convert: impl FnOnce(iris_decode::DecodedFrame) -> Result<T, DecodeError>,
    ) -> Result<Option<T>, VideoError> {
        let BinaryFrame::Video {
            keyframe,
            codec,
            timestamp_us,
            display_gen,
            data,
        } = frame
        else {
            return Ok(None);
        };
        let failed = |error: &DecodeError| {
            let codec = codec_label(codec);
            VideoError::Failed(format!("{codec} video cannot be shown: {error}"))
        };
        let current = match &mut self.0 {
            Some(current) if current.codec == codec => current,
            outdated => outdated.insert(Current {
                codec,
                decoder: start(codec),
            }),
        };
        let decoded = current
            .decoder
            .as_mut()
            .map_err(|error| failed(error))?
            .decode(&data, timestamp_us, display_gen, keyframe)
            .and_then(|picture| picture.map(convert).transpose());
        decoded.map_err(|error| match error {
            DecodeError::AwaitingKeyframe => VideoError::NeedsKeyframe,
            // Another keyframe would fail the same way.
            error if keyframe => failed(&error),
            _ => VideoError::NeedsKeyframe,
        })
    }
}

fn start(codec: VideoCodec) -> Result<Box<dyn VideoDecoder>, DecodeError> {
    match codec {
        VideoCodec::H264 => create_decoder(Codec::H264),
        VideoCodec::Hevc => create_decoder(Codec::Hevc),
        VideoCodec::Av1 => Err(DecodeError::NoDecoder),
    }
}

impl FrameReceiver for PlatformDecoder {
    fn receive(&mut self, frame: BinaryFrame) -> Result<Option<DecodedFrame>, VideoError> {
        self.decode(frame, |picture| {
            Ok(DecodedFrame {
                width: picture.width,
                height: picture.height,
                display_gen: picture.display_gen,
                bgra: picture.buffer.into_packed_bgra(picture.width)?,
            })
        })
    }

    #[cfg(target_os = "macos")]
    fn receive_surface(
        &mut self,
        frame: BinaryFrame,
    ) -> Result<Option<crate::integration::VideoPicture>, VideoError> {
        self.decode(frame, |picture| {
            let iris_decode::FrameBuffer::CvPixelBuffer(buffer) = picture.buffer else {
                return Err(DecodeError::InvalidData("a picture that is not on the GPU"));
            };
            Ok(crate::integration::VideoPicture {
                display_gen: picture.display_gen,
                surface: crate::video_surface::VideoFrameSurface::Metal(buffer),
            })
        })
    }

    #[cfg(windows)]
    fn receive_surface(
        &mut self,
        frame: BinaryFrame,
    ) -> Result<Option<crate::integration::VideoPicture>, VideoError> {
        use crate::video_surface::VideoFrameSurface;

        let picture = self.decode(frame, |picture| {
            let surface = match picture.buffer {
                iris_decode::FrameBuffer::Shared(shared) => VideoFrameSurface::from_shared(shared),
                buffer => {
                    let bgra = buffer.into_packed_bgra(picture.width)?;
                    VideoFrameSurface::from_bgra(picture.width, picture.height, bgra)
                }
            };
            Ok((picture.display_gen, surface))
        })?;
        let Some((display_gen, surface)) = picture else {
            return Ok(None);
        };
        let surface = surface.map_err(VideoError::Failed)?;
        Ok(Some(crate::integration::VideoPicture {
            display_gen,
            surface,
        }))
    }
}

#[cfg(all(test, any(target_os = "windows", target_os = "macos")))]
mod tests {
    use super::*;

    /// A keyframe and two delta frames; see the decoder's own tests.
    const CLIP: &[u8] = include_bytes!("../../../iris-decode/tests/fixtures/320x180.h264");

    #[test]
    fn pictures_are_packed_and_lost_streams_ask_for_a_keyframe() {
        let mut starts: Vec<_> = (0..CLIP.len())
            .filter(|&i| CLIP[i..].starts_with(&[0, 0, 0, 1, 9]))
            .collect();
        starts.push(CLIP.len());
        let video = |unit: usize, keyframe| BinaryFrame::Video {
            keyframe,
            codec: VideoCodec::H264,
            timestamp_us: 0,
            display_gen: 4,
            data: CLIP[starts[unit]..starts[unit + 1]].into(),
        };
        let mut decoder = factory()().unwrap();
        let lost = decoder.receive(video(1, false)).err();
        assert_eq!(lost, Some(VideoError::NeedsKeyframe));

        let picture = decoder.receive(video(0, true)).ok().flatten().unwrap();
        assert_eq!(
            (picture.width, picture.height, picture.display_gen),
            (320, 180, 4)
        );
        assert_eq!(picture.bgra.len(), 320 * 180 * 4);
        // The last row is blue on the left and red on the right.
        let row = &picture.bgra[179 * 320 * 4..];
        assert!(row[0] > 240 && row[319 * 4 + 2] > 240);

        let picture = decoder.receive_surface(video(1, false)).ok().flatten();
        let picture = picture.unwrap();
        assert_eq!(
            (picture.surface.size(), picture.display_gen),
            ((320, 180), 4)
        );
        #[cfg(target_os = "macos")]
        assert!(matches!(
            picture.surface,
            crate::video_surface::VideoFrameSurface::Metal(_)
        ));

        let broken = |keyframe| BinaryFrame::Video {
            keyframe,
            codec: VideoCodec::H264,
            timestamp_us: 0,
            display_gen: 4,
            data: b"not H.264"[..].into(),
        };
        let lost = decoder.receive(broken(false)).err();
        assert_eq!(lost, Some(VideoError::NeedsKeyframe));
        let failed = decoder.receive(broken(true)).err();
        assert!(matches!(failed, Some(VideoError::Failed(_))));
    }

    #[test]
    fn the_decoder_follows_the_codec_of_the_frames() {
        const HEVC: &[u8] = include_bytes!("../../../iris-decode/tests/fixtures/320x180.hevc");
        // The first frame of a clip, up to the delimiter that starts the second one.
        let keyframe = |codec, clip: &'static [u8]| {
            let second = (1..clip.len()).find(|&i| clip[i..].starts_with(&clip[..5]));
            BinaryFrame::Video {
                keyframe: true,
                codec,
                timestamp_us: 0,
                display_gen: 4,
                data: clip[..second.unwrap()].into(),
            }
        };
        let mut decoder = factory()().unwrap();
        for _ in 0..2 {
            let shown = decoder.receive(keyframe(VideoCodec::H264, CLIP));
            assert!(matches!(shown, Ok(Some(_))));
            let shown = decoder.receive(keyframe(VideoCodec::Hevc, HEVC));
            if hevc_decode_available() {
                assert!(matches!(shown, Ok(Some(_))));
            } else if cfg!(windows) {
                assert!(matches!(shown, Err(VideoError::Failed(_))));
            }
        }
    }
}
