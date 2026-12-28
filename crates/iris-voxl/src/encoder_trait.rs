//! The seam between Iris and its video encoders. [`create_encoder`] picks one.

use std::sync::OnceLock;

use bytes::Bytes;
use iris_proto::protocol::VideoCodec;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EncoderConfig {
    /// What the packets will have. An encoder that can't make it fails instead of making another.
    pub codec: VideoCodec,
    /// Even, because every encoder here produces 4:2:0 video.
    pub width: u32,
    /// Even, like `width`.
    pub height: u32,
    pub fps: u32,
    pub max_kbps: u32,
    /// Floor for encoders that need one. Those here ignore it and spend less whenever the
    /// picture is simple.
    pub min_kbps: u32,
}

impl EncoderConfig {
    pub(crate) fn validate(&self) -> Result<(), String> {
        if self.codec == VideoCodec::Av1 {
            return Err("there is no AV1 encoder".into());
        }
        let ok_size = |n: u32| n > 0 && n % 2 == 0 && n <= 16384;
        if !ok_size(self.width) || !ok_size(self.height) {
            return Err(format!(
                "bad video size {}x{}: both sides must be even and between 2 and 16384",
                self.width, self.height
            ));
        }
        if self.fps == 0 {
            return Err("fps must be above 0".into());
        }
        if self.max_kbps == 0 || self.min_kbps > self.max_kbps {
            return Err(format!(
                "bad bitrate range {}-{} kbit/s",
                self.min_kbps, self.max_kbps
            ));
        }
        Ok(())
    }

    /// For encoders that make nothing but H.264.
    fn validate_h264(&self) -> Result<(), String> {
        if self.codec != VideoCodec::H264 {
            return Err(format!("no encoder for {:?} works here", self.codec));
        }
        self.validate()
    }
}

/// Whether this machine has a hardware HEVC encoder. Looks only once.
pub fn hevc_encode_available() -> bool {
    static AVAILABLE: OnceLock<bool> = OnceLock::new();
    *AVAILABLE.get_or_init(crate::hw_encoder::hevc_available)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FrameFormat {
    /// One packed plane, as Windows captures.
    Bgra,
    /// Y, then interleaved UV.
    Nv12,
    /// Y, U and V.
    I420,
    /// No planes: the picture is still on the GPU that captured it.
    #[cfg(windows)]
    Gpu(crate::win::gpu::GpuPicture),
    /// No planes: the NV12 picture is still where macOS captured it.
    #[cfg(target_os = "macos")]
    PixelBuffer(crate::mac::stream::PixelBuffer),
}

#[derive(Debug, Clone, Copy)]
pub struct Plane<'a> {
    pub data: &'a [u8],
    /// Bytes from one row to the next.
    pub stride: usize,
}

/// One captured picture, the size of the encoder's [`EncoderConfig`].
#[derive(Debug, Clone)]
pub struct Frame<'a> {
    pub format: FrameFormat,
    pub planes: &'a [Plane<'a>],
    pub timestamp_us: u64,
}

impl Frame<'_> {
    /// Checks that the planes hold a whole `cfg`-sized picture, which encoders rely on when
    /// they hand the pointers to native code.
    pub(crate) fn validate(&self, cfg: &EncoderConfig) -> Result<(), String> {
        #[cfg(windows)]
        if let FrameFormat::Gpu(picture) = &self.format {
            if picture.size() != (cfg.width, cfg.height) {
                return Err(format!("{picture:?} is not {}x{}", cfg.width, cfg.height));
            }
        }
        #[cfg(target_os = "macos")]
        if let FrameFormat::PixelBuffer(picture) = &self.format {
            if picture.size() != (cfg.width, cfg.height) {
                return Err(format!("{picture:?} is not {}x{}", cfg.width, cfg.height));
            }
        }
        let (w, h) = (cfg.width as usize, cfg.height as usize);
        // Bytes per row and rows of each plane.
        let layout: &[(usize, usize)] = match self.format {
            FrameFormat::Bgra => &[(w * 4, h)],
            FrameFormat::Nv12 => &[(w, h), (w, h / 2)],
            FrameFormat::I420 => &[(w, h), (w / 2, h / 2), (w / 2, h / 2)],
            #[cfg(windows)]
            FrameFormat::Gpu(_) => &[],
            #[cfg(target_os = "macos")]
            FrameFormat::PixelBuffer(_) => &[],
        };
        if self.planes.len() != layout.len() {
            return Err(format!(
                "{:?} frame with {} planes instead of {}",
                self.format,
                self.planes.len(),
                layout.len()
            ));
        }
        for (i, (p, &(row, rows))) in self.planes.iter().zip(layout).enumerate() {
            // The last row may end without padding.
            let need = p
                .stride
                .checked_mul(rows - 1)
                .and_then(|n| n.checked_add(row));
            // Native encoders take strides as i32.
            let stride_ok = p.stride >= row && i32::try_from(p.stride).is_ok();
            if !stride_ok || need.is_none_or(|n| p.data.len() < n) {
                return Err(format!(
                    "{:?} plane {i} is too small for {w}x{h}: {} bytes, stride {}",
                    self.format,
                    p.data.len(),
                    p.stride
                ));
            }
        }
        Ok(())
    }
}

/// One encoded picture in Annex B format, with SPS and PPS before each keyframe, and before those
/// the VPS for HEVC.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EncodedPacket {
    pub data: Bytes,
    pub is_keyframe: bool,
    /// The timestamp of the frame this packet holds.
    pub timestamp_us: u64,
}

/// A video encoder. The first packet it returns is a keyframe.
pub trait VideoEncoder: Send {
    /// Encodes one frame. `None` means the encoder has taken the frame but has no packet ready;
    /// packets come out in frame order. A frame it rejects leaves the encoder usable.
    fn encode(&mut self, frame: &Frame) -> Result<Option<EncodedPacket>, String>;

    /// Makes the next encoded frame a keyframe.
    fn request_keyframe(&mut self);

    /// Applies new settings from the next frame on. A new size starts with a keyframe. On an
    /// error the old settings stay in force.
    fn reconfigure(&mut self, cfg: &EncoderConfig) -> Result<(), String>;
}

/// The best encoder that works here: the system's own, then x264 if it is built in. Only
/// hardware encodes HEVC, so without that, H.264 is the better choice. `first` is the format of the
/// first frame.
pub fn create_encoder(
    cfg: &EncoderConfig,
    first: &FrameFormat,
) -> Result<Box<dyn VideoEncoder>, String> {
    cfg.validate()?;
    #[cfg(not(target_os = "windows"))]
    let _ = first;
    #[cfg(target_os = "windows")]
    match crate::hw_encoder::MediaFoundationEncoder::new(cfg, first) {
        Ok(encoder) => return Ok(Box::new(encoder)),
        Err(e) => log::warn!("no Media Foundation encoder: {e}"),
    }
    #[cfg(target_os = "macos")]
    match crate::hw_encoder::VideoToolboxEncoder::new(cfg) {
        Ok(encoder) => return Ok(Box::new(encoder)),
        Err(e) => log::warn!("no VideoToolbox encoder: {e}"),
    }
    #[cfg(feature = "x264")]
    return Ok(Box::new(X264Encoder::new(cfg)?));
    #[cfg(not(feature = "x264"))]
    {
        log::warn!("no video encoder: the stream will carry no picture");
        Ok(Box::new(StubEncoder::new(cfg)?))
    }
}

/// Produces packets with real H.264 NAL headers but no picture, for tests and for builds
/// without an encoder.
pub struct StubEncoder {
    cfg: EncoderConfig,
    keyframe: bool,
}

impl StubEncoder {
    pub fn new(cfg: &EncoderConfig) -> Result<Self, String> {
        cfg.validate_h264()?;
        Ok(Self {
            cfg: cfg.clone(),
            keyframe: true,
        })
    }
}

impl VideoEncoder for StubEncoder {
    fn encode(&mut self, frame: &Frame) -> Result<Option<EncodedPacket>, String> {
        frame.validate(&self.cfg)?;
        let is_keyframe = std::mem::take(&mut self.keyframe);
        // A start code, then the NAL header of an IDR or a non-IDR slice.
        let data: &'static [u8] = if is_keyframe {
            &[0, 0, 0, 1, 0x65]
        } else {
            &[0, 0, 0, 1, 0x41]
        };
        Ok(Some(EncodedPacket {
            data: Bytes::from_static(data),
            is_keyframe,
            timestamp_us: frame.timestamp_us,
        }))
    }

    fn request_keyframe(&mut self) {
        self.keyframe = true;
    }

    fn reconfigure(&mut self, cfg: &EncoderConfig) -> Result<(), String> {
        cfg.validate_h264()?;
        self.keyframe |= (cfg.width, cfg.height) != (self.cfg.width, self.cfg.height);
        self.cfg = cfg.clone();
        Ok(())
    }
}

#[cfg(feature = "x264")]
pub use x264::X264Encoder;

#[cfg(feature = "x264")]
mod x264 {
    use super::*;
    use crate::convert::I420;
    use crate::encoder::{self, Planes};

    /// voxl's default quality (--crf).
    const CRF: f32 = 24.0;

    /// Software H.264 through voxl's x264 wrapper.
    pub struct X264Encoder {
        enc: encoder::Encoder,
        cfg: EncoderConfig,
        threads: usize,
        /// Where captured formats are converted to what x264 takes.
        i420: I420,
        keyframe: bool,
    }

    fn open(cfg: &EncoderConfig, threads: usize) -> Result<encoder::Encoder, String> {
        encoder::Encoder::new(&encoder::EncoderConfig {
            width: cfg.width,
            height: cfg.height,
            fps: cfg.fps,
            preset: "ultrafast".into(),
            threads: threads as u32,
            crf: CRF,
            max_kbps: cfg.max_kbps,
        })
    }

    impl X264Encoder {
        pub fn new(cfg: &EncoderConfig) -> Result<Self, String> {
            cfg.validate_h264()?;
            // As voxl's server does: more sliced threads only add CPU.
            let cores = std::thread::available_parallelism().map_or(4, |n| n.get());
            let threads = (cores / 4).clamp(1, 4);
            Ok(Self {
                enc: open(cfg, threads)?,
                cfg: cfg.clone(),
                threads,
                i420: I420::new(cfg.width as usize, cfg.height as usize),
                keyframe: true,
            })
        }

        /// Fills `self.i420` from a captured frame, with each platform's own converter.
        fn convert(&mut self, frame: &Frame) -> Result<(), String> {
            let h = self.cfg.height as usize;
            match (&frame.format, frame.planes) {
                #[cfg(not(target_os = "macos"))]
                (FrameFormat::Bgra, [p]) => {
                    crate::convert::convert_band(
                        p.data,
                        p.stride,
                        &mut self.i420,
                        0,
                        h,
                        self.threads,
                    );
                    Ok(())
                }
                #[cfg(target_os = "macos")]
                (FrameFormat::Nv12, [y, uv]) => {
                    crate::convert::convert_nv12_band(
                        y.data.as_ptr(),
                        y.stride,
                        uv.data.as_ptr(),
                        uv.stride,
                        &mut self.i420,
                        0,
                        h,
                        self.threads,
                    );
                    Ok(())
                }
                (format, _) => Err(format!("x264 can't take {format:?} frames on this OS")),
            }
        }
    }

    impl VideoEncoder for X264Encoder {
        fn encode(&mut self, frame: &Frame) -> Result<Option<EncodedPacket>, String> {
            frame.validate(&self.cfg)?;
            let planes = if let (FrameFormat::I420, [y, u, v]) = (&frame.format, frame.planes) {
                if u.stride != v.stride {
                    return Err("x264 needs the same stride for U and V".into());
                }
                Planes {
                    y: y.data,
                    u: u.data,
                    v: v.data,
                    stride_y: y.stride,
                    stride_uv: u.stride,
                }
            } else {
                self.convert(frame)?;
                Planes {
                    y: &self.i420.y,
                    u: &self.i420.u,
                    v: &self.i420.v,
                    stride_y: self.i420.width,
                    stride_uv: self.i420.stride_uv(),
                }
            };
            let mut out = Vec::new();
            let ts_ms = (frame.timestamp_us / 1000) as i64;
            let e = self
                .enc
                .encode(&planes, ts_ms, self.keyframe, None, None, &mut out)?;
            if out.is_empty() {
                return Ok(None);
            }
            self.keyframe = false;
            Ok(Some(EncodedPacket {
                data: out.into(),
                is_keyframe: e.keyframe,
                // Zero-latency x264 returns each frame's packet at once.
                timestamp_us: frame.timestamp_us,
            }))
        }

        fn request_keyframe(&mut self) {
            self.keyframe = true;
        }

        fn reconfigure(&mut self, cfg: &EncoderConfig) -> Result<(), String> {
            cfg.validate_h264()?;
            let resized = (cfg.width, cfg.height) != (self.cfg.width, self.cfg.height);
            if resized || cfg.fps != self.cfg.fps {
                // x264 can't change these in place; a new encoder opens with a keyframe.
                self.enc = open(cfg, self.threads)?;
                self.i420 = I420::new(cfg.width as usize, cfg.height as usize);
                self.keyframe = true;
            } else if cfg.max_kbps != self.cfg.max_kbps {
                self.enc.set_rate(CRF, cfg.max_kbps);
            }
            self.cfg = cfg.clone();
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const CFG: EncoderConfig = EncoderConfig {
        codec: VideoCodec::H264,
        width: 64,
        height: 48,
        fps: 60,
        max_kbps: 8000,
        min_kbps: 500,
    };

    /// Encodes a grey I420 picture of `w`x`h`.
    fn encode(
        enc: &mut dyn VideoEncoder,
        (w, h): (usize, usize),
        timestamp_us: u64,
    ) -> Result<EncodedPacket, String> {
        let (y, uv) = (vec![90; w * h], vec![128; w * h / 4]);
        let plane = |data, stride| Plane { data, stride };
        let planes = [plane(&y[..], w), plane(&uv, w / 2), plane(&uv, w / 2)];
        enc.encode(&Frame {
            format: FrameFormat::I420,
            planes: &planes,
            timestamp_us,
        })
        .map(|p| p.expect("no packet for the frame"))
    }

    /// What every [`VideoEncoder`] has to do, whatever produces the bits.
    fn check_contract(enc: &mut dyn VideoEncoder) {
        let small = (64, 48);
        // The type of each NAL unit in the packet.
        let nal_types = |p: &EncodedPacket| -> Vec<u8> {
            p.data
                .windows(4)
                .filter(|w| w[..3] == [0, 0, 1])
                .map(|w| w[3] & 0x1f)
                .collect()
        };

        let first = encode(enc, small, 16_667).unwrap();
        assert!(first.is_keyframe);
        assert!(nal_types(&first).contains(&5), "keyframe without an IDR");
        assert_eq!(first.timestamp_us, 16_667);

        let second = encode(enc, small, 33_333).unwrap();
        assert!(!second.is_keyframe);
        assert!(!nal_types(&second).contains(&5));
        assert_eq!(second.timestamp_us, 33_333);

        enc.request_keyframe();
        assert!(encode(enc, small, 50_000).unwrap().is_keyframe);
        assert!(!encode(enc, small, 66_667).unwrap().is_keyframe);

        // A new bitrate doesn't cost a keyframe; a new size needs one.
        let slower = EncoderConfig {
            max_kbps: 4000,
            ..CFG
        };
        enc.reconfigure(&slower).unwrap();
        assert!(!encode(enc, small, 83_333).unwrap().is_keyframe);
        let bigger = EncoderConfig {
            width: 128,
            height: 96,
            ..slower
        };
        enc.reconfigure(&bigger).unwrap();
        assert!(
            encode(enc, small, 100_000).is_err(),
            "frame of the old size"
        );
        assert!(encode(enc, (128, 96), 100_000).unwrap().is_keyframe);

        // Rejected settings change nothing.
        for bad in [
            EncoderConfig {
                codec: VideoCodec::Av1,
                ..CFG
            },
            EncoderConfig { width: 63, ..CFG },
            EncoderConfig { height: 0, ..CFG },
            EncoderConfig { fps: 0, ..CFG },
            EncoderConfig { max_kbps: 0, ..CFG },
            EncoderConfig {
                min_kbps: 9000,
                ..CFG
            },
        ] {
            assert!(enc.reconfigure(&bad).is_err(), "{bad:?} accepted");
        }
        assert!(!encode(enc, (128, 96), 116_667).unwrap().is_keyframe);
    }

    #[test]
    fn stub_encoder_keeps_the_contract() {
        check_contract(&mut StubEncoder::new(&CFG).unwrap());
    }

    #[test]
    fn default_encoder_keeps_the_contract() {
        check_contract(&mut *create_encoder(&CFG, &FrameFormat::Bgra).unwrap());
    }

    #[cfg(all(feature = "x264", not(target_os = "macos")))]
    #[test]
    fn x264_takes_captured_bgra() {
        let mut enc = X264Encoder::new(&CFG).unwrap();
        let data = [200; 64 * 48 * 4];
        let packet = enc
            .encode(&Frame {
                format: FrameFormat::Bgra,
                planes: &[Plane {
                    data: &data,
                    stride: 64 * 4,
                }],
                timestamp_us: 0,
            })
            .unwrap()
            .unwrap();
        assert!(packet.is_keyframe);
    }

    #[test]
    fn frames_that_would_be_read_out_of_bounds_are_rejected() {
        let data = [0; 64 * 48 * 4];
        let check = |format, planes: &[Plane]| {
            Frame {
                format,
                planes,
                timestamp_us: 0,
            }
            .validate(&CFG)
        };
        let plane = |len: usize, stride| Plane {
            data: &data[..len],
            stride,
        };

        // A padded stride, with no padding after the last row.
        let padded = [plane(80 * 47 + 64, 80), plane(80 * 23 + 64, 80)];
        assert_eq!(check(FrameFormat::Nv12, &padded), Ok(()));
        assert!(check(FrameFormat::Nv12, &padded[..1]).is_err());
        assert_eq!(check(FrameFormat::Bgra, &[plane(64 * 48 * 4, 256)]), Ok(()));
        assert!(check(FrameFormat::Bgra, &[plane(64 * 48 * 4 - 1, 256)]).is_err());
        assert!(check(FrameFormat::Bgra, &[plane(64 * 48 * 4, 255)]).is_err());
        assert!(check(FrameFormat::Bgra, &[plane(64 * 48 * 4, usize::MAX)]).is_err());
    }
}
