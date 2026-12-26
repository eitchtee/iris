//! Low-latency audio output: 48 kHz interleaved stereo `f32`.

use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering::*};
use std::sync::Arc;

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use thiserror::Error;

pub const SAMPLE_RATE: u32 = 48_000;
pub const CHANNELS: usize = 2;

/// The first byte of an audio packet with interleaved little-endian `i16` stereo.
const PCM: u8 = 0x01;
/// The first byte of an audio packet with an Opus packet.
#[cfg(feature = "opus-audio")]
const OPUS: u8 = 0x02;

/// 100 ms. This is also the most delay that a backlog can add.
const PLAYER_FRAMES: usize = SAMPLE_RATE as usize / 10;
/// Per-frame decay of the step where sound stops or resumes: inaudible after about 5 ms.
const DECLICK_DECAY: f32 = 0.98;
/// Per-frame approach to a new volume, so that changes do not crackle.
const GAIN_STEP: f32 = 0.01;

/// Bounded lock-free queue of stereo frames, for one producer thread and one consumer thread.
#[derive(Debug)]
pub struct AudioRingBuffer {
    /// `f32` bits. Atomic so that misuse from several threads garbles sound, not memory.
    samples: Box<[AtomicU32]>,
    /// Samples ever written and read. Their difference is what is buffered.
    written: AtomicUsize,
    read: AtomicUsize,
    overruns: AtomicU64,
    underruns: AtomicU64,
    // Consumer state.
    starved: AtomicBool,
    last: [AtomicU32; CHANNELS],
    residual: [AtomicU32; CHANNELS],
}

impl AudioRingBuffer {
    /// Holds up to `frames` stereo frames, and at least one.
    pub fn new(frames: usize) -> Self {
        Self {
            samples: (0..frames.max(1) * CHANNELS)
                .map(|_| AtomicU32::new(0))
                .collect(),
            written: AtomicUsize::new(0),
            read: AtomicUsize::new(0),
            overruns: AtomicU64::new(0),
            underruns: AtomicU64::new(0),
            // Silence before the first push is not an underrun.
            starved: AtomicBool::new(true),
            last: Default::default(),
            residual: Default::default(),
        }
    }

    /// Queues whole stereo frames and returns how many fit. The rest are dropped, as is a
    /// trailing half frame.
    pub fn push(&self, pcm: &[f32]) -> usize {
        let written = self.written.load(Relaxed);
        let free = self.samples.len() - written.wrapping_sub(self.read.load(Acquire));
        let wanted = pcm.len() / CHANNELS;
        let frames = wanted.min(free / CHANNELS);
        let count = frames * CHANNELS;
        for (i, sample) in pcm[..count].iter().enumerate() {
            self.slot(written.wrapping_add(i))
                .store(sample.to_bits(), Relaxed);
        }
        self.written.store(written.wrapping_add(count), Release);
        self.overruns.fetch_add((wanted - frames) as u64, Relaxed);
        frames
    }

    /// Fills `out` and returns how many frames came from the queue. The rest fade to silence, and
    /// sound fades back in when it resumes.
    pub fn pop(&self, out: &mut [f32]) -> usize {
        let read = self.read.load(Relaxed);
        let buffered = self.written.load(Acquire).wrapping_sub(read) / CHANNELS;
        let frames = buffered.min(out.len() / CHANNELS);

        let mut starved = self.starved.load(Relaxed);
        let mut last = load(&self.last);
        let mut residual = load(&self.residual);
        let (whole, partial) = out.as_chunks_mut::<CHANNELS>();
        for (i, frame) in whole.iter_mut().enumerate() {
            let empty = i >= frames;
            let step = empty != starved;
            starved = empty;
            if step && empty {
                self.underruns.fetch_add(1, Relaxed);
            }
            for (c, out) in frame.iter_mut().enumerate() {
                let target = if empty {
                    0.0
                } else {
                    f32::from_bits(self.slot(read.wrapping_add(i * CHANNELS + c)).load(Relaxed))
                };
                if step {
                    residual[c] = last[c] - target;
                }
                last[c] = target + residual[c];
                *out = last[c];
                residual[c] *= DECLICK_DECAY;
                if residual[c].abs() < 1e-5 {
                    residual[c] = 0.0;
                }
            }
        }
        partial.fill(0.0);

        self.starved.store(starved, Relaxed);
        store(&self.last, last);
        store(&self.residual, residual);
        self.read
            .store(read.wrapping_add(frames * CHANNELS), Release);
        frames
    }

    /// Frames waiting to be played.
    pub fn buffered(&self) -> usize {
        // `read` first: `written` can only be ahead of it.
        let read = self.read.load(Acquire);
        let samples = self.written.load(Acquire).wrapping_sub(read);
        samples.min(self.samples.len()) / CHANNELS
    }

    /// Frames dropped because the buffer was full.
    pub fn overruns(&self) -> u64 {
        self.overruns.load(Relaxed)
    }

    /// Times that playback ran dry.
    pub fn underruns(&self) -> u64 {
        self.underruns.load(Relaxed)
    }

    fn slot(&self, position: usize) -> &AtomicU32 {
        &self.samples[position % self.samples.len()]
    }
}

fn load(from: &[AtomicU32; CHANNELS]) -> [f32; CHANNELS] {
    [0, 1].map(|c| f32::from_bits(from[c].load(Relaxed)))
}

fn store(to: &[AtomicU32; CHANNELS], values: [f32; CHANNELS]) {
    for (to, value) in to.iter().zip(values) {
        to.store(value.to_bits(), Relaxed);
    }
}

#[derive(Debug, Error)]
pub enum AudioError {
    #[error("no audio output device")]
    NoDevice,
    #[error("audio output: {0}")]
    Device(#[from] cpal::Error),
    #[error("damaged audio packet, or a format this build cannot play")]
    Packet,
    #[cfg(feature = "opus-audio")]
    #[error("Opus: {0}")]
    Opus(#[from] opus::Error),
}

struct Shared {
    ring: AudioRingBuffer,
    muted: AtomicBool,
    /// `f32` bits.
    volume: AtomicU32,
    failed: AtomicBool,
}

impl Shared {
    fn new(muted: bool) -> Self {
        Self {
            ring: AudioRingBuffer::new(PLAYER_FRAMES),
            muted: AtomicBool::new(muted),
            volume: AtomicU32::new(1f32.to_bits()),
            failed: AtomicBool::new(false),
        }
    }

    fn target_gain(&self) -> f32 {
        if self.muted.load(Relaxed) {
            0.0
        } else {
            f32::from_bits(self.volume.load(Relaxed))
        }
    }

    /// Fills one device buffer. `gain` carries over to the next one.
    fn render(&self, out: &mut [f32], gain: &mut f32) {
        // Muted sound is still consumed, so unmuting does not play old sound.
        self.ring.pop(out);
        apply_gain(out, gain, self.target_gain());
    }
}

/// Plays PCM on the default output device until dropped.
pub struct AudioPlayer {
    shared: Arc<Shared>,
    _stream: cpal::Stream,
}

impl AudioPlayer {
    pub fn new() -> Result<Self, AudioError> {
        Self::with_muted(false)
    }

    /// Starts muted if asked, without a fade-out of the first sound.
    pub fn with_muted(muted: bool) -> Result<Self, AudioError> {
        let device = cpal::default_host()
            .default_output_device()
            .ok_or(AudioError::NoDevice)?;
        let shared = Arc::new(Shared::new(muted));
        let (output, errors) = (shared.clone(), shared.clone());
        let mut gain = shared.target_gain();
        let stream = device.build_output_stream(
            cpal::StreamConfig {
                // The callback gets this layout whatever the device has: the system maps it.
                channels: CHANNELS as u16,
                sample_rate: SAMPLE_RATE,
                buffer_size: cpal::BufferSize::Default,
            },
            move |out: &mut [f32], _: &cpal::OutputCallbackInfo| output.render(out, &mut gain),
            move |error| {
                use cpal::ErrorKind::*;
                // The stream keeps playing after these.
                if matches!(error.kind(), DeviceChanged | RealtimeDenied | Xrun) {
                    tracing::debug!(%error, "audio output");
                } else {
                    tracing::warn!(%error, "audio output failed");
                    errors.failed.store(true, Relaxed);
                }
            },
            None,
        )?;
        stream.play()?;
        Ok(Self {
            shared,
            _stream: stream,
        })
    }

    /// Queues interleaved stereo samples and returns how many frames fit. Call it from one thread
    /// at a time.
    pub fn push_pcm(&self, pcm: &[f32]) -> usize {
        self.shared.ring.push(pcm)
    }

    pub fn set_muted(&self, muted: bool) {
        self.shared.muted.store(muted, Relaxed);
    }

    /// Sets the volume, clamped to `0.0..=1.0`.
    pub fn set_volume(&self, volume: f32) {
        // `max` turns NaN into 0, which `clamp` would keep.
        let volume = volume.max(0.0).clamp(0.0, 1.0);
        self.shared.volume.store(volume.to_bits(), Relaxed);
    }

    /// Whether the device was lost. Create a new player to resume.
    pub fn has_failed(&self) -> bool {
        self.shared.failed.load(Relaxed)
    }

    /// The queue behind this player, for its fill level and counters.
    pub fn buffer(&self) -> &AudioRingBuffer {
        &self.shared.ring
    }
}

fn apply_gain(pcm: &mut [f32], gain: &mut f32, target: f32) {
    if *gain == 0.0 && target == 0.0 {
        pcm.fill(0.0);
        return;
    }
    for frame in pcm.chunks_mut(CHANNELS) {
        *gain += (target - *gain) * GAIN_STEP;
        if (target - *gain).abs() < 1e-4 {
            *gain = target;
        }
        for sample in frame {
            *sample *= *gain;
        }
    }
}

/// Decodes the host's audio packets to PCM for [`AudioPlayer::push_pcm`].
#[derive(Default)]
pub struct PacketDecoder {
    pcm: Vec<f32>,
    #[cfg(feature = "opus-audio")]
    opus: Option<OpusDecoder>,
}

impl PacketDecoder {
    /// Decodes one packet to interleaved stereo.
    pub fn decode(&mut self, packet: &[u8]) -> Result<&[f32], AudioError> {
        match packet.split_first() {
            Some((&PCM, data)) if data.len() % (2 * CHANNELS) == 0 => {
                let (samples, _) = data.as_chunks::<2>();
                self.pcm.clear();
                self.pcm.extend(
                    samples
                        .iter()
                        .map(|&s| f32::from(i16::from_le_bytes(s)) / 32768.0),
                );
                Ok(&self.pcm)
            }
            #[cfg(feature = "opus-audio")]
            Some((&OPUS, data)) => match &mut self.opus {
                Some(opus) => opus.decode(data),
                none => none.insert(OpusDecoder::new()?).decode(data),
            },
            _ => Err(AudioError::Packet),
        }
    }
}

/// Decodes bare Opus packets.
#[cfg(feature = "opus-audio")]
pub struct OpusDecoder {
    decoder: opus::Decoder,
    pcm: Vec<f32>,
}

#[cfg(feature = "opus-audio")]
impl OpusDecoder {
    pub fn new() -> Result<Self, AudioError> {
        Ok(Self {
            decoder: opus::Decoder::new(SAMPLE_RATE, opus::Channels::Stereo)?,
            // 120 ms, the longest Opus packet.
            pcm: vec![0.0; SAMPLE_RATE as usize * 120 / 1000 * CHANNELS],
        })
    }

    /// Decodes one packet to interleaved stereo.
    pub fn decode(&mut self, packet: &[u8]) -> Result<&[f32], AudioError> {
        let frames = self.decoder.decode_float(packet, &mut self.pcm, false)?;
        Ok(&self.pcm[..frames * CHANNELS])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A ring whose fade-in is over, so samples come out exactly as pushed.
    fn started(frames: usize) -> AudioRingBuffer {
        let ring = AudioRingBuffer::new(frames);
        ring.push(&[0.0; 2]);
        assert_eq!(ring.pop(&mut [0.0; 2]), 1);
        ring
    }

    #[test]
    fn keeps_order_across_the_wrap() {
        let ring = started(4);
        for i in 0..10 {
            let pcm = [1, 2, 3, 4, 5, 6].map(|n| (i * 6 + n) as f32);
            assert_eq!(ring.push(&pcm), 3);
            assert_eq!(ring.buffered(), 3);
            let mut out = [0.0; 6];
            assert_eq!(ring.pop(&mut out), 3);
            assert_eq!(out, pcm);
        }
        assert_eq!((ring.overruns(), ring.underruns()), (0, 0));
    }

    #[test]
    fn overrun_drops_what_does_not_fit() {
        let ring = started(2);
        assert_eq!(ring.push(&[1.0, 2.0, 3.0, 4.0, 5.0, 6.0]), 2);
        assert_eq!(ring.overruns(), 1);
        let mut out = [0.0; 4];
        ring.pop(&mut out);
        assert_eq!(out, [1.0, 2.0, 3.0, 4.0]);
    }

    #[test]
    fn underrun_fades_out_and_back_in() {
        let ring = started(1000);
        ring.push(&[1.0, -1.0]);
        let mut out = [0.0; 2000];
        assert_eq!(ring.pop(&mut out), 1);
        assert_eq!(out[1998..], [0.0, 0.0]);
        ring.pop(&mut [0.0; 100]);
        assert_eq!(ring.underruns(), 1, "one gap counts once");

        ring.push(&[1.0; 2000]);
        let mut resumed = [0.0; 2000];
        ring.pop(&mut resumed);
        assert_eq!(resumed[1998..], [1.0, 1.0]);

        let left: Vec<f32> = out.iter().chain(&resumed).step_by(2).copied().collect();
        for pair in left.windows(2) {
            assert!((pair[1] - pair[0]).abs() < 0.03, "click: {pair:?}");
        }
    }

    #[test]
    fn passes_samples_between_threads() {
        let ring = started(64);
        const FRAMES: usize = 20_000;
        std::thread::scope(|scope| {
            scope.spawn(|| {
                let mut next = 0;
                while next < FRAMES {
                    if ring.buffered() < 64 {
                        next += ring.push(&[next as f32, -(next as f32)]);
                    } else {
                        std::thread::yield_now();
                    }
                }
            });
            let mut expected = 0;
            while expected < FRAMES {
                let mut out = [0.0; 2];
                // Popping only when there is data avoids underrun fades.
                if ring.buffered() == 0 {
                    std::thread::yield_now();
                    continue;
                }
                assert_eq!(ring.pop(&mut out), 1);
                assert_eq!(out, [expected as f32, -(expected as f32)]);
                expected += 1;
            }
        });
        assert_eq!((ring.overruns(), ring.underruns()), (0, 0));
    }

    #[test]
    fn gain_ramps_to_its_target() {
        let mut gain = 1.0;
        let mut pcm = [1.0; 4000];
        apply_gain(&mut pcm, &mut gain, 0.0);
        assert!(pcm[0] > 0.98);
        assert_eq!(pcm[3999], 0.0);
    }

    #[test]
    fn mute_silences_every_channel() {
        for channels in [2, 6, 8] {
            let shared = Shared::new(false);
            let mut gain = shared.target_gain();
            let mut out = vec![0.0; 480 * channels];
            let mut play = |gain: &mut f32| {
                shared.ring.push(&vec![0.5; out.len()]);
                shared.render(&mut out, gain);
                out.clone()
            };
            // Past the fade-in of the ring.
            for _ in 0..3 {
                play(&mut gain);
            }
            assert!(play(&mut gain).iter().all(|&s| s == 0.5));

            shared.muted.store(true, Relaxed);
            // The fade takes about 20 ms.
            for _ in 0..3 {
                play(&mut gain);
            }
            assert!(play(&mut gain).iter().all(|&s| s == 0.0), "{channels}");
        }
    }

    #[test]
    fn starting_muted_plays_nothing() {
        let shared = Shared::new(true);
        let mut gain = shared.target_gain();
        shared.ring.push(&[0.5; 960]);
        let mut out = [1.0; 960];
        shared.render(&mut out, &mut gain);
        assert_eq!(out, [0.0; 960]);
        assert_eq!(shared.ring.buffered(), 0, "unmuting would play old sound");
    }

    #[test]
    fn decodes_pcm_packets_and_refuses_damaged_ones() {
        let mut decoder = PacketDecoder::default();
        // -32768, 16384, 0, 1.
        let packet = [PCM, 0x00, 0x80, 0x00, 0x40, 0, 0, 1, 0];
        let expected = [-1.0, 0.5, 0.0, 1.0 / 32768.0];
        assert_eq!(decoder.decode(&packet).unwrap(), expected);
        for bad in [&[][..], &packet[..4], &[0x7f, 0, 0, 0, 0]] {
            assert!(decoder.decode(bad).is_err(), "{bad:?}");
        }
    }

    #[cfg(feature = "opus-audio")]
    #[test]
    fn decodes_an_opus_packet() {
        let mut encoder = opus::Encoder::new(
            SAMPLE_RATE,
            opus::Channels::Stereo,
            opus::Application::Audio,
        )
        .expect("encoder");
        let packet = encoder.encode_vec_float(&[0.0; 960], 4000).expect("packet");
        let packet = [&[OPUS], packet.as_slice()].concat();
        let mut decoder = PacketDecoder::default();
        // 480 frames of stereo.
        assert_eq!(decoder.decode(&packet).expect("decodes").len(), 960);
        assert!(decoder.decode(&[OPUS, 0xff, 0xff, 0xff]).is_err());
    }

    #[test]
    fn plays_on_the_default_device() {
        // Build machines may have no audio device.
        let Ok(player) = AudioPlayer::new() else {
            eprintln!("skipped: no audio output");
            return;
        };
        player.set_muted(true);
        player.set_volume(f32::NAN);
        assert_eq!(player.push_pcm(&[0.0; 960]), 480);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while player.buffer().buffered() > 0 && !player.has_failed() {
            assert!(std::time::Instant::now() < deadline, "nothing was played");
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }
}
