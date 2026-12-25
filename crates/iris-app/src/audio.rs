//! Plays the sound of a session on the default output device.

use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::Arc;
use std::time::{Duration, Instant};

#[cfg(feature = "opus-audio")]
use iris_decode::audio::OpusDecoder;
use iris_decode::AudioPlayer;

/// Between attempts to open an output device.
const RETRY: Duration = Duration::from_secs(5);

/// Stays on one thread: some platforms do not let their audio streams move.
pub struct Sound {
    muted: Arc<AtomicBool>,
    /// Opened by the first packet, and again after the device was lost.
    output: Option<(OpusDecoder, AudioPlayer)>,
    next_try: Instant,
    reported: bool,
}

impl Sound {
    pub fn new(muted: Arc<AtomicBool>) -> Self {
        Self {
            muted,
            output: None,
            next_try: Instant::now(),
            reported: false,
        }
    }

    /// Fails only the first time that there is no way to play, because the session goes on.
    pub fn play(&mut self, packet: &[u8]) -> Result<(), String> {
        self.output.take_if(|(_, player)| player.has_failed());
        if self.output.is_none() && Instant::now() >= self.next_try {
            self.next_try = Instant::now() + RETRY;
            match open() {
                Ok(output) => self.output = Some(output),
                Err(_) if self.reported => {}
                Err(error) => {
                    self.reported = true;
                    return Err(format!("Sound cannot be played: {error}"));
                }
            }
        }
        if let Some((decoder, player)) = &mut self.output {
            player.set_muted(self.muted.load(Relaxed));
            // A damaged packet is only a short gap.
            if let Ok(pcm) = decoder.decode(packet) {
                player.push_pcm(pcm);
            }
        }
        Ok(())
    }
}

fn open() -> Result<(OpusDecoder, AudioPlayer), String> {
    let decoder = OpusDecoder::new().map_err(|error| error.to_string())?;
    let player = AudioPlayer::new().map_err(|error| error.to_string())?;
    Ok((decoder, player))
}

/// Never exists, so builds without Opus report that instead of playing.
#[cfg(not(feature = "opus-audio"))]
enum OpusDecoder {}

#[cfg(not(feature = "opus-audio"))]
impl OpusDecoder {
    fn new() -> Result<Self, &'static str> {
        Err("this build of Iris has no Opus decoder")
    }

    fn decode(&mut self, _: &[u8]) -> Result<&[f32], &'static str> {
        match *self {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Holds with and without an audio device or Opus.
    #[test]
    fn missing_output_is_reported_at_most_once() {
        let mut sound = Sound::new(Arc::new(AtomicBool::new(true)));
        let first = sound.play(&[]);
        assert_eq!(first.is_err(), sound.output.is_none());
        sound.output = None;
        sound.reported = true;
        sound.next_try = Instant::now();
        assert_eq!(sound.play(&[]), Ok(()));
    }
}
