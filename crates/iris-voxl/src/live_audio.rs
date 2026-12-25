//! Streams what this computer plays, and mutes its speakers while others listen.

use std::time::{Duration, Instant};
use std::{io, thread};

use bytes::Bytes;
use iris_proto::frame::BinaryFrame;
use tokio::sync::mpsc;

/// The first byte of a packet, before interleaved little-endian `i16` stereo at 48 kHz.
const PCM: u8 = 0x01;
/// 20 ms.
const PACKET_FRAMES: usize = 960;
/// Packets that wait for a slow connection, 100 ms. Players hold no more than that either.
const QUEUE: usize = 5;
const RETRY: Duration = Duration::from_secs(2);

/// Captures what the default output device plays until the receiver is dropped. It gets only
/// [`BinaryFrame::Audio`], 20 ms each and stamped with the time since the start. Silence is left
/// out, and so are packets that the receiver has no room for.
pub fn stream() -> io::Result<mpsc::Receiver<BinaryFrame>> {
    let (sender, receiver) = mpsc::channel(QUEUE);
    thread::Builder::new()
        .name("iris-audio".into())
        .spawn(move || {
            let started = Instant::now();
            let mut reported = false;
            while !sender.is_closed() {
                match platform::capture(Packets::new(sender.clone(), started)) {
                    Ok(()) => reported = false,
                    Err(e) => {
                        // Computers without an output device would repeat it forever.
                        if !std::mem::replace(&mut reported, true) {
                            log::warn!("cannot capture sound: {e}");
                        }
                        thread::sleep(RETRY);
                    }
                }
            }
        })?;
    Ok(receiver)
}

fn encode_pcm(samples: &[i16]) -> Bytes {
    let mut data = Vec::with_capacity(1 + samples.len() * 2);
    data.push(PCM);
    data.extend(samples.iter().flat_map(|s| s.to_le_bytes()));
    data.into()
}

/// Cuts captured sound into packets.
struct Packets {
    sender: mpsc::Sender<BinaryFrame>,
    started: Instant,
    pending: Vec<i16>,
}

impl Packets {
    fn new(sender: mpsc::Sender<BinaryFrame>, started: Instant) -> Self {
        Self {
            sender,
            started,
            pending: Vec::new(),
        }
    }

    /// Takes interleaved stereo.
    fn push(&mut self, samples: impl IntoIterator<Item = i16>) {
        self.pending.extend(samples);
        let mut packets = self.pending.chunks_exact(PACKET_FRAMES * 2);
        for samples in &mut packets {
            if samples.iter().any(|&s| s != 0) {
                let _ = self.sender.try_send(BinaryFrame::Audio {
                    timestamp_us: self.started.elapsed().as_micros() as u64,
                    data: encode_pcm(samples),
                });
            }
        }
        let rest = packets.remainder().len();
        self.pending.drain(..self.pending.len() - rest);
    }
}

/// Keeps the default output device muted until dropped. One that was muted already stays so.
/// A process that is killed drops nothing, so the speakers then stay muted.
///
/// On Windows this mutes the endpoint, not the sessions of programs: those are mixed before the
/// loopback, so muting them would silence clients too. With a sound card that has a mute switch of
/// its own (`ENDPOINT_HARDWARE_SUPPORT_MUTE`), loopback is measurably as loud as before; the ignored
/// test below checks it. Not verified for devices that Windows mutes in software.
///
/// shortcut: does not follow a change of the default device, follow it if hosts often switch.
pub struct HostSpeakerMuteGuard {
    /// `None` if there is nothing to undo.
    muted: Option<platform::Device>,
}

impl HostSpeakerMuteGuard {
    pub fn new() -> Result<Self, String> {
        let device = platform::Device::default_output()?;
        let muted = if device.is_muted()? {
            None
        } else {
            device.set_muted(true)?;
            Some(device)
        };
        Ok(Self { muted })
    }
}

impl Drop for HostSpeakerMuteGuard {
    fn drop(&mut self) {
        if let Some(Err(e)) = self.muted.as_ref().map(|d| d.set_muted(false)) {
            log::error!("cannot unmute the speakers: {e}");
        }
    }
}

/// WASAPI loopback.
#[cfg(windows)]
mod platform {
    use std::thread;
    use std::time::{Duration, Instant};

    use windows::core::Error;
    use windows::Win32::Media::Audio::Endpoints::IAudioEndpointVolume;
    use windows::Win32::Media::Audio::{
        IAudioCaptureClient, IAudioClient, IMMDevice, AUDCLNT_BUFFERFLAGS_SILENT,
        AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM, AUDCLNT_STREAMFLAGS_LOOPBACK,
        AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY,
    };
    use windows::Win32::System::Com::{CoTaskMemFree, CLSCTX_ALL};

    use super::Packets;
    use crate::win::audio_device::{com_init, device, wave_format};

    /// Loopback has no events of its own.
    const POLL: Duration = Duration::from_millis(10);
    /// How often to look for another default device.
    const DEVICE_CHECK: Duration = Duration::from_secs(1);
    /// 100 ms, in units of 100 ns.
    const BUFFER: i64 = 1_000_000;

    fn text(error: Error) -> String {
        error.to_string()
    }

    fn id(device: &IMMDevice) -> Result<String, String> {
        // SAFETY: the ID is a string that ends with a zero and is ours to free.
        unsafe {
            let id = device.GetId().map_err(text)?;
            let copy = id.to_string();
            CoTaskMemFree(Some(id.0.cast()));
            copy.map_err(|e| e.to_string())
        }
    }

    /// Returns when nobody listens any more or another device became the default.
    pub fn capture(mut packets: Packets) -> Result<(), String> {
        com_init();
        let source = device(None)?;
        let source_id = id(&source)?;
        // SAFETY: `GetBuffer` gives `frames` frames in the format asked for, until `ReleaseBuffer`.
        unsafe {
            let client: IAudioClient = source.Activate(CLSCTX_ALL, None).map_err(text)?;
            client
                .Initialize(
                    AUDCLNT_SHAREMODE_SHARED,
                    AUDCLNT_STREAMFLAGS_LOOPBACK
                        | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM
                        | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY,
                    BUFFER,
                    0,
                    &wave_format(2, false),
                    None,
                )
                .map_err(text)?;
            let buffer: IAudioCaptureClient = client.GetService().map_err(text)?;
            client.Start().map_err(text)?;
            let mut checked = Instant::now();
            while !packets.sender.is_closed() {
                thread::sleep(POLL);
                while buffer.GetNextPacketSize().map_err(text)? > 0 {
                    let (mut data, mut frames, mut flags) = (std::ptr::null_mut(), 0, 0);
                    buffer
                        .GetBuffer(&mut data, &mut frames, &mut flags, None, None)
                        .map_err(text)?;
                    let count = frames as usize * 2;
                    if flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32 != 0 || data.is_null() {
                        packets.push(std::iter::repeat_n(0, count));
                    } else {
                        let samples = std::slice::from_raw_parts(data.cast::<i16>(), count);
                        packets.push(samples.iter().copied());
                    }
                    buffer.ReleaseBuffer(frames).map_err(text)?;
                }
                if checked.elapsed() > DEVICE_CHECK {
                    checked = Instant::now();
                    if id(&device(None)?)? != source_id {
                        break;
                    }
                }
            }
            Ok(())
        }
    }

    /// By its ID, because the guard moves between threads and COM objects may not.
    pub struct Device(String);

    impl Device {
        pub fn default_output() -> Result<Self, String> {
            com_init();
            id(&device(None)?).map(Self)
        }

        fn volume(&self) -> Result<IAudioEndpointVolume, String> {
            com_init();
            unsafe { device(Some(&self.0))?.Activate(CLSCTX_ALL, None) }.map_err(text)
        }

        pub fn is_muted(&self) -> Result<bool, String> {
            unsafe { self.volume()?.GetMute() }
                .map(bool::from)
                .map_err(text)
        }

        pub fn set_muted(&self, muted: bool) -> Result<(), String> {
            unsafe { self.volume()?.SetMute(muted, std::ptr::null()) }.map_err(text)
        }
    }
}

/// ScreenCaptureKit, which takes the sound before the output device does, muted or not.
#[cfg(target_os = "macos")]
mod platform {
    use std::ffi::c_void;
    use std::sync::atomic::Ordering;
    use std::sync::Once;
    use std::thread;
    use std::time::Duration;

    use objc2_core_media::{CMTime, CMTimeFlags};
    use parking_lot::Mutex;

    use super::Packets;
    use crate::mac::ffi::*;
    use crate::mac::stream::{self, OutputType};

    const POLL: Duration = Duration::from_millis(200);

    /// Returns when nobody listens any more or macOS ended the stream.
    pub fn capture(packets: Packets) -> Result<(), String> {
        let sender = packets.sender.clone();
        let packets = Mutex::new(packets);
        // Sound comes with a display, whose picture is kept as small and rare as possible.
        let stream = stream::start(
            unsafe { CGMainDisplayID() },
            "audio",
            &[OutputType::Audio],
            |config| unsafe {
                config.setCapturesAudio(true);
                config.setSampleRate(48_000);
                config.setChannelCount(2);
                // A viewer in this same app would hear itself.
                config.setExcludesCurrentProcessAudio(true);
                config.setWidth(2);
                config.setHeight(2);
                config.setMinimumFrameInterval(CMTime {
                    value: 1,
                    timescale: 1,
                    flags: CMTimeFlags::Valid,
                    epoch: 0,
                });
            },
            move |buffer, kind| {
                if kind == OutputType::Audio {
                    if let Some(samples) = unsafe { samples(buffer) } {
                        packets.lock().push(samples);
                    }
                }
            },
        )?;
        while !sender.is_closed() {
            if stream.stopped.load(Ordering::Relaxed) {
                return Err("macOS stopped the capture".into());
            }
            thread::sleep(POLL);
        }
        Ok(())
    }

    /// The floats of a sample buffer, interleaved or not, as interleaved stereo.
    unsafe fn samples(buffer: CMSampleBufferRef) -> Option<Vec<i16>> {
        let format = CMSampleBufferGetFormatDescription(buffer);
        let format = CMAudioFormatDescriptionGetStreamBasicDescription(format).as_ref()?;
        if format.mFormatFlags & kAudioFormatFlagIsFloat == 0 || format.mBitsPerChannel != 32 {
            return None;
        }
        let mut list: AudioBufferList8 = std::mem::zeroed();
        // CoreMedia wants the exact size of the list.
        let mut size = 0;
        let mut block: CFTypeRef = std::ptr::null();
        CMSampleBufferGetAudioBufferListWithRetainedBlockBuffer(
            buffer,
            &mut size,
            std::ptr::null_mut(),
            0,
            std::ptr::null(),
            std::ptr::null(),
            kCMSampleBufferFlag_AudioBufferList_Assure16ByteAlignment,
            std::ptr::null_mut(),
        );
        if size == 0 || size > size_of::<AudioBufferList8>() {
            return None;
        }
        let status = CMSampleBufferGetAudioBufferListWithRetainedBlockBuffer(
            buffer,
            std::ptr::null_mut(),
            &mut list,
            size,
            std::ptr::null(),
            std::ptr::null(),
            kCMSampleBufferFlag_AudioBufferList_Assure16ByteAlignment,
            &mut block,
        );
        if status != 0 {
            return None;
        }
        let channel = |i: usize| {
            let b = &list.mBuffers[i];
            std::slice::from_raw_parts(b.mData.cast::<f32>(), b.mDataByteSize as usize / 4)
        };
        let convert = |s: f32| (s.clamp(-1.0, 1.0) * 32767.0) as i16;
        let stereo = match (list.mNumberBuffers, format.mChannelsPerFrame) {
            (2.., _) => Some(
                channel(0)
                    .iter()
                    .zip(channel(1))
                    .flat_map(|(&l, &r)| [convert(l), convert(r)])
                    .collect(),
            ),
            (1, 2) => Some(channel(0).iter().map(|&s| convert(s)).collect()),
            _ => None,
        };
        if !block.is_null() {
            CFRelease(block);
        }
        stereo
    }

    // Missing from `ffi`.
    #[allow(non_upper_case_globals)]
    const kAudioHardwarePropertyDefaultOutputDevice: u32 = u32::from_be_bytes(*b"dOut");
    #[allow(non_upper_case_globals)]
    const kAudioDevicePropertyMute: u32 = u32::from_be_bytes(*b"mute");

    #[link(name = "CoreAudio", kind = "framework")]
    extern "C" {
        fn AudioObjectSetPropertyData(
            object: u32,
            address: *const AudioObjectPropertyAddress,
            qualifier_size: u32,
            qualifier: *const c_void,
            size: u32,
            data: *const c_void,
        ) -> OSStatus;
    }

    const MUTE: AudioObjectPropertyAddress = AudioObjectPropertyAddress {
        mSelector: kAudioDevicePropertyMute,
        mScope: kAudioObjectPropertyScopeOutput,
        mElement: kAudioObjectPropertyElementMain,
    };

    fn get(object: u32, address: &AudioObjectPropertyAddress) -> Result<u32, OSStatus> {
        let (mut value, mut size) = (0u32, size_of::<u32>() as u32);
        let status = unsafe {
            AudioObjectGetPropertyData(
                object,
                address,
                0,
                std::ptr::null(),
                &mut size,
                (&raw mut value).cast(),
            )
        };
        if status == 0 {
            Ok(value)
        } else {
            Err(status)
        }
    }

    /// The device to unmute if the process exits, because quitting an app on macOS drops nothing.
    static MUTED: Mutex<Option<u32>> = Mutex::new(None);

    extern "C" fn unmute_at_exit() {
        if let Some(device) = MUTED.lock().take() {
            let _ = set_mute(device, false);
        }
    }

    fn set_mute(device: u32, muted: bool) -> Result<(), String> {
        let value = u32::from(muted);
        let status = unsafe {
            AudioObjectSetPropertyData(
                device,
                &MUTE,
                0,
                std::ptr::null(),
                size_of::<u32>() as u32,
                (&raw const value).cast(),
            )
        };
        if status == 0 {
            Ok(())
        } else {
            Err(format!("the output device cannot be muted ({status})"))
        }
    }

    pub struct Device(u32);

    impl Device {
        pub fn default_output() -> Result<Self, String> {
            let address = AudioObjectPropertyAddress {
                mSelector: kAudioHardwarePropertyDefaultOutputDevice,
                mScope: kAudioObjectPropertyScopeGlobal,
                mElement: kAudioObjectPropertyElementMain,
            };
            match get(kAudioObjectSystemObject, &address) {
                Ok(0) => Err("no output device".into()),
                Ok(device) => Ok(Self(device)),
                Err(status) => Err(format!("no default output device ({status})")),
            }
        }

        pub fn is_muted(&self) -> Result<bool, String> {
            // HDMI and DisplayPort devices often have no such switch.
            get(self.0, &MUTE)
                .map(|muted| muted != 0)
                .map_err(|status| format!("the output device cannot be muted ({status})"))
        }

        pub fn set_muted(&self, muted: bool) -> Result<(), String> {
            static AT_EXIT: Once = Once::new();
            AT_EXIT.call_once(|| {
                unsafe { libc::atexit(unmute_at_exit) };
            });
            set_mute(self.0, muted)?;
            *MUTED.lock() = muted.then_some(self.0);
            Ok(())
        }
    }
}

#[cfg(not(any(windows, target_os = "macos")))]
mod platform {
    const UNSUPPORTED: &str = "sharing sound is not supported on this system";

    pub fn capture(_: super::Packets) -> Result<(), String> {
        Err(UNSUPPORTED.into())
    }

    pub struct Device;

    impl Device {
        pub fn default_output() -> Result<Self, String> {
            Err(UNSUPPORTED.into())
        }

        pub fn is_muted(&self) -> Result<bool, String> {
            Err(UNSUPPORTED.into())
        }

        pub fn set_muted(&self, _: bool) -> Result<(), String> {
            Err(UNSUPPORTED.into())
        }
    }
}

#[cfg(test)]
mod tests {
    use iris_decode::audio::PacketDecoder;

    use super::*;

    #[test]
    fn packets_are_20_ms_that_clients_can_decode() {
        let (sender, mut receiver) = mpsc::channel(QUEUE);
        let mut packets = Packets::new(sender, Instant::now());
        let sound: Vec<i16> = (0..PACKET_FRAMES as i16 * 2).map(|i| i * 17 - 9).collect();
        packets.push(sound[..100].iter().copied());
        assert!(receiver.try_recv().is_err());
        packets.push(sound[100..].iter().chain(&[5, 6]).copied());

        let packet = data(receiver.try_recv().unwrap());
        assert_eq!(packet.len(), 1 + 3840);
        let expected: Vec<f32> = sound.iter().map(|&s| f32::from(s) / 32768.0).collect();
        let mut decoder = PacketDecoder::default();
        assert_eq!(decoder.decode(&packet).unwrap(), expected);
        assert_eq!(packets.pending, [5, 6]);

        packets.pending.clear();
        packets.push(vec![0; PACKET_FRAMES * 2]);
        assert!(receiver.try_recv().is_err(), "silence was sent");
    }

    fn data(frame: BinaryFrame) -> Bytes {
        match frame {
            BinaryFrame::Audio { data, .. } => data,
            other => panic!("{other:?}"),
        }
    }

    /// The loudest sample that `receiver` gets while a quiet tone plays.
    fn peak(receiver: &mut mpsc::Receiver<BinaryFrame>, player: &iris_decode::AudioPlayer) -> f32 {
        let mut decoder = PacketDecoder::default();
        let mut peak = 0f32;
        let mut phase = 0u32;
        // What was captured before does not count.
        let settled = Instant::now() + Duration::from_millis(400);
        while Instant::now() < settled + Duration::from_millis(600) {
            while player.buffer().buffered() < 2400 {
                let tone: Vec<f32> = (0..480)
                    .flat_map(|i| {
                        let s = ((phase + i) as f32 * 440.0 * std::f32::consts::TAU / 48_000.0)
                            .sin()
                            * 0.003;
                        [s, s]
                    })
                    .collect();
                phase = (phase + 480) % 48_000;
                player.push_pcm(&tone);
            }
            while let Ok(packet) = receiver.try_recv() {
                if Instant::now() > settled {
                    let packet = data(packet);
                    let pcm = decoder.decode(&packet).unwrap();
                    peak = pcm.iter().fold(peak, |p, s| p.max(s.abs()));
                }
            }
            thread::sleep(Duration::from_millis(5));
        }
        peak
    }

    #[test]
    #[ignore = "plays a faint tone and mutes the speakers for a second: use --nocapture"]
    fn muted_speakers_are_still_heard_by_clients() {
        let player = iris_decode::AudioPlayer::new().unwrap();
        let mut receiver = stream().unwrap();
        let device = platform::Device::default_output().unwrap();
        let before = device.is_muted().unwrap();
        let open = peak(&mut receiver, &player);
        let guard = HostSpeakerMuteGuard::new().unwrap();
        assert!(device.is_muted().unwrap());
        let muted = peak(&mut receiver, &player);
        drop(guard);
        assert_eq!(device.is_muted().unwrap(), before);
        println!("peak {open} with the speakers on, {muted} with them muted");
        assert!(open > 0.001 && muted > 0.001);
    }
}
