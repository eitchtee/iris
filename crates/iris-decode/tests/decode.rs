//! Decodes real H.264 with the platform's decoder.
//!
//! Each clip holds a keyframe and two delta frames. The left half is blue, red, then blue, and the
//! right half is the other colour. 180 and 360 are not multiples of 16, so the pictures are also
//! cropped. Made with ffmpeg and x264 (`-tune zerolatency`, `aud=1`, BT.601 limited range).
#![cfg(any(target_os = "windows", target_os = "macos"))]

use iris_decode::{create_default_decoder, DecodeError, DecodedFrame, FrameBuffer, VideoDecoder};

const SMALL: &[u8] = include_bytes!("fixtures/320x180.h264");
const LARGE: &[u8] = include_bytes!("fixtures/640x360.h264");
const RED: [u8; 3] = [0, 0, 255];
const BLUE: [u8; 3] = [255, 0, 0];

/// Splits a clip into frames at its access unit delimiters.
fn frames(clip: &[u8]) -> Vec<&[u8]> {
    let delimiter = [0, 0, 0, 1, 9];
    let mut starts: Vec<_> = (0..clip.len())
        .filter(|&i| clip[i..].starts_with(&delimiter))
        .collect();
    starts.push(clip.len());
    starts.windows(2).map(|w| &clip[w[0]..w[1]]).collect()
}

fn assert_halves(frame: &DecodedFrame, left: [u8; 3], right: [u8; 3]) {
    match &frame.buffer {
        FrameBuffer::BgraCpu { data, stride } => {
            let (w, h) = (frame.width as usize, frame.height as usize);
            assert_eq!(data.len(), *stride as usize * h);
            for y in [0, h / 2, h - 1] {
                for (x, want) in [(0, left), (w / 4, left), (w * 3 / 4, right), (w - 1, right)] {
                    let pixel = &data[y * *stride as usize + x * 4..][..4];
                    let close = pixel.iter().zip(want).all(|(a, b)| a.abs_diff(b) <= 12);
                    assert!(close, "({x}, {y}) is {pixel:?}, want {want:?}");
                }
            }
        }
        // Its size came from the picture itself.
        #[cfg(target_os = "macos")]
        FrameBuffer::CvPixelBuffer(_) => {}
    }
}

fn play(decoder: &mut dyn VideoDecoder, clip: &[u8], size: (u32, u32), display_gen: u32) {
    let units = frames(clip);
    assert_eq!(units.len(), 3);
    for (i, unit) in units.into_iter().enumerate() {
        let timestamp = 1_000_000 + i as u64;
        let frame = decoder
            .decode(unit, timestamp, display_gen, i == 0)
            .expect("decodes")
            .expect("a picture for every frame, with no delay");
        assert_eq!((frame.width, frame.height), size);
        assert_eq!(
            (frame.timestamp_us, frame.display_gen),
            (timestamp, display_gen)
        );
        let (left, right) = if i == 1 { (RED, BLUE) } else { (BLUE, RED) };
        assert_halves(&frame, left, right);
    }
}

#[test]
fn follows_resolution_changes() {
    let mut decoder = create_default_decoder();
    println!("decoding with {}", decoder.backend_name());
    play(&mut *decoder, SMALL, (320, 180), 1);
    play(&mut *decoder, LARGE, (640, 360), 2);
    play(&mut *decoder, SMALL, (320, 180), 3);
}

#[test]
fn resumes_only_at_a_keyframe() {
    let mut decoder = create_default_decoder();
    let delta = frames(SMALL)[1];
    let awaits_keyframe = |decoder: &mut dyn VideoDecoder| {
        let result = decoder.decode(delta, 0, 0, false);
        assert!(matches!(result, Err(DecodeError::AwaitingKeyframe)));
    };
    awaits_keyframe(&mut *decoder);
    play(&mut *decoder, SMALL, (320, 180), 0);
    decoder.flush().expect("flushes");
    awaits_keyframe(&mut *decoder);
    play(&mut *decoder, SMALL, (320, 180), 0);
    assert!(decoder.decode(b"not H.264", 0, 0, false).is_err());
    awaits_keyframe(&mut *decoder);
    play(&mut *decoder, SMALL, (320, 180), 0);
}

#[test]
fn moves_between_threads() {
    let mut decoder = create_default_decoder();
    play(&mut *decoder, SMALL, (320, 180), 0);
    std::thread::spawn(move || play(&mut *decoder, LARGE, (640, 360), 1))
        .join()
        .expect("decodes on another thread");
    play(&mut *create_default_decoder(), SMALL, (320, 180), 2);
}
