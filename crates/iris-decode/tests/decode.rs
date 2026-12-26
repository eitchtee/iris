//! Decodes real H.264 and HEVC with the platform's decoder.
//!
//! Each clip holds a keyframe and two delta frames. The left half is blue, red, then blue, and the
//! right half is the other colour. 180, 360 and 1080 are not multiples of 16, so the pictures are
//! also cropped. Made with ffmpeg, x264 and x265 (`-tune zerolatency`, `aud=1`, BT.601 limited range).
#![cfg(any(target_os = "windows", target_os = "macos"))]

use iris_decode::{
    create_decoder, create_default_decoder, hevc_decode_available, Codec, DecodeError,
    DecodedFrame, VideoDecoder,
};

const SMALL: &[u8] = include_bytes!("fixtures/320x180.h264");
const LARGE: &[u8] = include_bytes!("fixtures/640x360.h264");
const SMALL_HEVC: &[u8] = include_bytes!("fixtures/320x180.hevc");
const LARGE_HEVC: &[u8] = include_bytes!("fixtures/640x360.hevc");
/// Also the size that the Windows decoder starts out with.
const FULL_HD_HEVC: &[u8] = include_bytes!("fixtures/1920x1080.hevc");
const RED: [u8; 3] = [0, 0, 255];
const BLUE: [u8; 3] = [255, 0, 0];

/// Splits a clip into frames at its access unit delimiters.
fn frames(clip: &[u8]) -> Vec<&[u8]> {
    // Every clip starts with one: a start code, and a header that differs between the codecs.
    let delimiter = &clip[..5];
    let mut starts: Vec<_> = (0..clip.len())
        .filter(|&i| clip[i..].starts_with(delimiter))
        .collect();
    starts.push(clip.len());
    starts.windows(2).map(|w| &clip[w[0]..w[1]]).collect()
}

fn assert_halves(frame: &DecodedFrame, left: [u8; 3], right: [u8; 3]) {
    let (w, h) = (frame.width as usize, frame.height as usize);
    let bgra = frame.buffer.clone().into_packed_bgra(frame.width);
    let bgra = bgra.expect("can be copied");
    assert_eq!(bgra.len(), w * h * 4);
    for y in [0, h / 2, h - 1] {
        for (x, want) in [(0, left), (w / 4, left), (w * 3 / 4, right), (w - 1, right)] {
            let pixel = &bgra[(y * w + x) * 4..][..4];
            let close = pixel.iter().zip(want).all(|(a, b)| a.abs_diff(b) <= 12);
            assert!(close, "({x}, {y}) is {pixel:?}, want {want:?}");
        }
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

#[test]
fn hevc_decodes_wherever_it_is_available() {
    let available = hevc_decode_available();
    println!("HEVC available: {available}");
    if !available {
        // A Mac without the video engine still decodes in software.
        #[cfg(target_os = "windows")]
        assert!(matches!(
            create_decoder(Codec::Hevc),
            Err(DecodeError::NoDecoder
                | DecodeError::Platform {
                    operation: "attaching the GPU",
                    ..
                })
        ));
        return;
    }
    let mut decoder = create_decoder(Codec::Hevc).expect("available");
    println!("decoding with {}", decoder.backend_name());
    play(&mut *decoder, SMALL_HEVC, (320, 180), 1);
    play(&mut *decoder, LARGE_HEVC, (640, 360), 2);
    play(
        &mut *create_decoder(Codec::Hevc).expect("available"),
        FULL_HD_HEVC,
        (1920, 1080),
        0,
    );
    decoder.flush().expect("flushes");
    let delta = decoder.decode(frames(SMALL_HEVC)[1], 0, 0, false);
    assert!(matches!(delta, Err(DecodeError::AwaitingKeyframe)));
    play(&mut *decoder, SMALL_HEVC, (320, 180), 3);
}
