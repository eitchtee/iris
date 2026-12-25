//! Video through the platform's H.264 decoder.

use std::sync::Arc;

use iris_decode::{create_default_decoder, DecodeError, VideoDecoder};
use iris_proto::frame::BinaryFrame;

use crate::integration::{DecodedFrame, DecoderFactory, FrameReceiver, VideoError};

pub fn factory() -> DecoderFactory {
    Arc::new(|| Ok(Box::new(PlatformDecoder(create_default_decoder()))))
}

struct PlatformDecoder(Box<dyn VideoDecoder>);

impl FrameReceiver for PlatformDecoder {
    fn receive(&mut self, frame: BinaryFrame) -> Result<Option<DecodedFrame>, VideoError> {
        let BinaryFrame::Video {
            keyframe,
            timestamp_us,
            display_gen,
            data,
        } = frame
        else {
            return Ok(None);
        };
        let decoded = self
            .0
            .decode(&data, timestamp_us, display_gen, keyframe)
            .and_then(|picture| {
                let Some(picture) = picture else {
                    return Ok(None);
                };
                Ok(Some(DecodedFrame {
                    width: picture.width,
                    height: picture.height,
                    display_gen: picture.display_gen,
                    bgra: picture.buffer.into_packed_bgra(picture.width)?,
                }))
            });
        decoded.map_err(|error| match error {
            DecodeError::AwaitingKeyframe => VideoError::NeedsKeyframe,
            // Another keyframe would fail the same way.
            error if keyframe || matches!(error, DecodeError::NoDecoder) => {
                VideoError::Failed(format!("Video cannot be shown: {error}"))
            }
            _ => VideoError::NeedsKeyframe,
        })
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

        let broken = |keyframe| BinaryFrame::Video {
            keyframe,
            timestamp_us: 0,
            display_gen: 4,
            data: b"not H.264"[..].into(),
        };
        let lost = decoder.receive(broken(false)).err();
        assert_eq!(lost, Some(VideoError::NeedsKeyframe));
        let failed = decoder.receive(broken(true)).err();
        assert!(matches!(failed, Some(VideoError::Failed(_))));
    }
}
