//! Plays the sound of a session on the default output device.

use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::Arc;
use std::time::{Duration, Instant};

use iris_decode::audio::PacketDecoder;
use iris_decode::AudioPlayer;

/// Between attempts to open an output device.
const RETRY: Duration = Duration::from_secs(5);

/// Stays on one thread: some platforms do not let their audio streams move.
pub struct Sound {
    muted: Arc<AtomicBool>,
    /// Opened by the first packet to be heard, and again after the device was lost. Closed while
    /// muted, because on macOS sound has come out of an open one all the same.
    output: Option<(PacketDecoder, AudioPlayer)>,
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
        if self.muted.load(Relaxed) {
            self.output = None;
            // Unmuting is heard at once.
            self.next_try = Instant::now();
            return Ok(());
        }
        self.output.take_if(|(_, player)| player.has_failed());
        if self.output.is_none() && Instant::now() >= self.next_try {
            self.next_try = Instant::now() + RETRY;
            match AudioPlayer::new() {
                Ok(player) => self.output = Some((PacketDecoder::default(), player)),
                Err(_) if self.reported => {}
                Err(error) => {
                    self.reported = true;
                    return Err(format!("Sound cannot be played: {error}"));
                }
            }
        }
        if let Some((decoder, player)) = &mut self.output {
            // A damaged packet is only a short gap.
            if let Ok(pcm) = decoder.decode(packet) {
                player.push_pcm(pcm);
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Holds with and without an audio device.
    #[test]
    fn missing_output_is_reported_at_most_once() {
        let mut sound = Sound::new(Arc::default());
        let first = sound.play(&[]);
        assert_eq!(first.is_err(), sound.output.is_none());
        sound.output = None;
        sound.reported = true;
        sound.next_try = Instant::now();
        assert_eq!(sound.play(&[]), Ok(()));
    }

    #[test]
    fn muting_closes_the_output_and_unmuting_opens_it_at_once() {
        let muted = Arc::new(AtomicBool::new(false));
        let mut sound = Sound::new(muted.clone());
        // Build machines may have no audio device.
        let has_device = sound.play(&[]).is_ok();
        assert_eq!(sound.output.is_some(), has_device);

        muted.store(true, Relaxed);
        assert_eq!(sound.play(&[]), Ok(()));
        assert!(sound.output.is_none());
        assert!(sound.next_try <= Instant::now(), "waits to retry");

        muted.store(false, Relaxed);
        assert_eq!(sound.play(&[]), Ok(()));
        assert_eq!(sound.output.is_some(), has_device);
    }
}
