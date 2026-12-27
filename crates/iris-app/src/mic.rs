//! Sends the default microphone to the host.

use std::sync::mpsc::{self, RecvTimeoutError};
use std::thread;
use std::time::Duration;

use bytes::Bytes;
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use tokio::sync::mpsc::WeakUnboundedSender;

use crate::client::ClientCommand;

/// What hosts take.
const SAMPLE_RATE: u32 = 48_000;
/// 20 ms of `i16` samples.
const CHUNK_BYTES: usize = 960 * 2;
/// How often to look whether the user has just refused the microphone.
const PERMISSION_CHECK: Duration = Duration::from_secs(1);
const DENIED: &str =
    "Iris may not use the microphone. Allow it in the privacy settings of this computer.";

/// Records until it is dropped.
pub struct Microphone {
    /// To the thread that has the device: why to stop, or `None` if the user wants it.
    stop: mpsc::Sender<Option<String>>,
}

impl Microphone {
    /// Returns at once. `failed` gets the reason if it ends by itself.
    pub fn start(
        commands: WeakUnboundedSender<ClientCommand>,
        failed: impl FnOnce(String) + Send + 'static,
    ) -> Self {
        let (stop, stopped) = mpsc::channel();
        let errors = stop.clone();
        thread::spawn(move || {
            if let Err(error) = record(commands, errors, &stopped) {
                failed(error);
            }
        });
        Self { stop }
    }

    /// Records nothing.
    #[cfg(test)]
    pub fn for_test() -> Self {
        Self {
            stop: mpsc::channel().0,
        }
    }
}

impl Drop for Microphone {
    fn drop(&mut self) {
        let _ = self.stop.send(None);
    }
}

fn record(
    commands: WeakUnboundedSender<ClientCommand>,
    errors: mpsc::Sender<Option<String>>,
    stopped: &mpsc::Receiver<Option<String>>,
) -> Result<(), String> {
    // Without permission, macOS delivers silence instead of an error.
    if is_denied() {
        return Err(DENIED.into());
    }
    let device = cpal::default_host()
        .default_input_device()
        .ok_or("No microphone was found.")?;
    let unusable = |error: cpal::Error| match error.kind() {
        cpal::ErrorKind::PermissionDenied => DENIED.into(),
        _ => format!(
            "The microphone cannot be used: {error}. Check that the privacy settings of this \
             computer allow it."
        ),
    };
    let config = device.default_input_config().map_err(unusable)?.config();
    let mut chunks = Chunks::new(config.channels, config.sample_rate);
    let stream = device
        .build_input_stream(
            config,
            move |samples: &[f32], _: &cpal::InputCallbackInfo| {
                let Some(commands) = commands.upgrade() else {
                    return;
                };
                chunks.push(samples, |pcm| {
                    let _ = commands.send(ClientCommand::SendMic(pcm));
                });
            },
            move |error| {
                use cpal::ErrorKind::*;
                // The stream goes on after these.
                if !matches!(error.kind(), DeviceChanged | RealtimeDenied | Xrun) {
                    let _ = errors.send(Some(format!("The microphone stopped: {error}")));
                }
            },
            None,
        )
        .map_err(unusable)?;
    stream.play().map_err(unusable)?;
    loop {
        match stopped.recv_timeout(PERMISSION_CHECK) {
            Ok(Some(error)) => return Err(error),
            Ok(None) | Err(RecvTimeoutError::Disconnected) => return Ok(()),
            // The user may have answered the question that opening the device made macOS ask.
            Err(RecvTimeoutError::Timeout) if is_denied() => return Err(DENIED.into()),
            Err(RecvTimeoutError::Timeout) => {}
        }
    }
}

#[cfg(target_os = "macos")]
fn is_denied() -> bool {
    use objc2::{class, msg_send};
    use objc2_foundation::ns_string;

    #[link(name = "AVFoundation", kind = "framework")]
    extern "C" {}

    // `AVMediaTypeAudio`.
    let audio = ns_string!("soun");
    let status: isize =
        unsafe { msg_send![class!(AVCaptureDevice), authorizationStatusForMediaType: audio] };
    // Restricted and denied.
    matches!(status, 1 | 2)
}

/// Opening the device fails instead.
#[cfg(not(target_os = "macos"))]
fn is_denied() -> bool {
    false
}

/// Turns what a device records into chunks for the host: 48 kHz, mono, little-endian `i16`.
///
/// shortcut: interpolates between samples without a low-pass filter, add one if devices above 48 kHz
/// that pick up ultrasound turn out to hiss.
struct Chunks {
    channels: usize,
    /// Recorded samples for each one sent.
    step: f64,
    /// Of the next sample to send, counted from `last`.
    position: f64,
    last: f32,
    pending: Vec<u8>,
}

impl Chunks {
    fn new(channels: u16, sample_rate: u32) -> Self {
        Self {
            channels: channels.max(1).into(),
            step: f64::from(sample_rate) / f64::from(SAMPLE_RATE),
            position: 0.0,
            last: 0.0,
            pending: Vec::with_capacity(CHUNK_BYTES),
        }
    }

    /// Takes interleaved samples, and keeps what doesn't fill a chunk for the next time.
    fn push(&mut self, samples: &[f32], mut send: impl FnMut(Bytes)) {
        for frame in samples.chunks_exact(self.channels) {
            let mono = frame.iter().sum::<f32>() / self.channels as f32;
            while self.position < 1.0 {
                let sample = self.last + (mono - self.last) * self.position as f32;
                // The cast clamps what is too loud.
                let sample = (sample * 32768.0) as i16;
                self.pending.extend(sample.to_le_bytes());
                if self.pending.len() == CHUNK_BYTES {
                    send(Bytes::copy_from_slice(&self.pending));
                    self.pending.clear();
                }
                self.position += self.step;
            }
            self.position -= 1.0;
            self.last = mono;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Records `frames` in buffers of an odd size, as devices do.
    fn sent(channels: u16, sample_rate: u32, samples: &[f32]) -> Vec<i16> {
        let mut chunks = Chunks::new(channels, sample_rate);
        let mut sent = Vec::new();
        for buffer in samples.chunks(usize::from(channels) * 441) {
            chunks.push(buffer, |pcm| {
                assert_eq!(pcm.len(), 1920);
                let (samples, _) = pcm.as_chunks::<2>();
                sent.extend(samples.iter().map(|s| i16::from_le_bytes(*s)));
            });
        }
        sent
    }

    #[test]
    fn channels_are_mixed_to_one_and_too_loud_ones_are_clamped() {
        let stereo = [[0.5, 0.0], [-1.0, -1.0], [3.0, 3.0], [0.5, -0.5]];
        let samples: Vec<_> = stereo.iter().cycle().take(961).flatten().copied().collect();
        let sent = sent(2, 48_000, &samples);
        assert_eq!(sent.len(), 960);
        // The first one is what was there before.
        assert_eq!(sent[..5], [0, 8192, -32768, 32767, 0]);
    }

    #[test]
    fn every_rate_becomes_48_khz_without_gaps() {
        for sample_rate in [16_000, 44_100, 48_000, 96_000] {
            let wave = |second: f64| (second * 440.0 * std::f64::consts::TAU).sin() * 0.5;
            // A second, and what the last chunk needs.
            let count = sample_rate + sample_rate / 100;
            let samples: Vec<_> = (0..count)
                .map(|n| wave(f64::from(n) / f64::from(sample_rate)) as f32)
                .collect();
            let sent = sent(1, sample_rate, &samples);
            assert_eq!(sent.len(), 48_000, "{sample_rate}");
            for (n, sample) in sent.iter().enumerate().skip(10) {
                // One recorded sample late.
                let second = n as f64 / 48_000.0 - 1.0 / f64::from(sample_rate);
                let off = f64::from(*sample) / 32768.0 - wave(second);
                assert!(off.abs() < 0.005, "{sample_rate}, {n}: {off}");
            }
        }
    }
}
