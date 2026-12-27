//! Plays a client's microphone where programs on this computer can record it.

use std::sync::Arc;
use std::{io, thread};

use parking_lot::Mutex;

#[cfg(target_os = "macos")]
use crate::mac::mic::{find_device, play};
use crate::mic::Queue;
#[cfg(windows)]
use crate::win::mic::{find_device, play};

/// Plays into the first virtual audio cable, or the default output device if there is none. Closes the
/// device when dropped.
pub struct MicSink(Arc<Mutex<Queue>>);

impl MicSink {
    /// Returns at once. Problems with the device are only logged.
    pub fn open() -> io::Result<Self> {
        let queue = Arc::<Mutex<Queue>>::default();
        let playing = queue.clone();
        thread::Builder::new()
            .name("iris-mic".into())
            .spawn(move || {
                let device = find_device(None);
                if device.is_none() {
                    log::warn!(
                        "microphone: playing into the default output device instead, so clients \
                         may hear themselves"
                    );
                }
                play(device.as_deref(), playing);
            })?;
        Ok(Self(queue))
    }

    /// Takes 48 kHz mono `i16` samples, little-endian.
    pub fn push(&self, pcm: &[u8]) {
        let samples = pcm.chunks_exact(2);
        let samples = samples.map(|s| i16::from_le_bytes([s[0], s[1]]));
        self.0.lock().push(samples);
    }
}

impl Drop for MicSink {
    fn drop(&mut self) {
        self.0.lock().closed = true;
    }
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use super::*;
    use crate::mic::{next_frame, FRAME};

    #[test]
    fn plays_the_newest_sound_in_order() {
        let sink = MicSink(Arc::default());
        // 200 ms, of which 120 are kept.
        let samples = 0..10 * FRAME as i16;
        let pcm: Vec<u8> = samples.flat_map(i16::to_le_bytes).collect();
        sink.push(&pcm);
        let mut frame = [0; FRAME];
        for first in (4..10).map(|n| n * FRAME as i16) {
            next_frame(&sink.0, &mut frame);
            assert_eq!(frame[..2], [first, first + 1]);
        }
        next_frame(&sink.0, &mut frame);
        assert_eq!(frame, [0; FRAME]);
    }

    /// Holds with and without an audio device.
    #[test]
    fn dropping_it_ends_the_playback() {
        let sink = MicSink::open().unwrap();
        sink.push(&[0; 2 * FRAME]);
        thread::sleep(Duration::from_millis(300));
        let queue = Arc::downgrade(&sink.0);
        drop(sink);
        let deadline = Instant::now() + Duration::from_secs(10);
        while queue.strong_count() > 0 {
            assert!(Instant::now() < deadline, "still playing");
            thread::sleep(Duration::from_millis(10));
        }
    }
}
