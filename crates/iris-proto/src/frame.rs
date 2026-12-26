//! Binary WebSocket frames for high-frequency streams. Integers are big-endian.

use bytes::{Buf, BufMut, Bytes, BytesMut};

use crate::{hid::HidUsage, protocol::VideoCodec, ProtoError};

const VIDEO: u8 = 0x01;
const AUDIO: u8 = 0x02;
const MIC: u8 = 0x03;
const MOUSE_REL: u8 = 0x04;
const RAW_KEY: u8 = 0x05;

const FLAG_KEYFRAME: u8 = 0x01;
const FLAG_HEVC: u8 = 0x02;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BinaryFrame {
    /// NAL units in Annex B format.
    Video {
        keyframe: bool,
        /// Never AV1, which has no flag.
        codec: VideoCodec,
        timestamp_us: u64,
        /// Incremented by the host whenever the streamed display or its geometry changes.
        display_gen: u32,
        data: Bytes,
    },
    /// Opus packet, host to client.
    Audio {
        timestamp_us: u64,
        data: Bytes,
    },
    /// Opus packet, client to host.
    Mic {
        data: Bytes,
    },
    MouseRelative {
        dx: i32,
        dy: i32,
    },
    RawKey {
        hid_usage: HidUsage,
        down: bool,
    },
}

impl BinaryFrame {
    fn encoded_len(&self) -> usize {
        1 + match self {
            Self::Video { data, .. } => 13 + data.len(),
            Self::Audio { data, .. } => 8 + data.len(),
            Self::Mic { data } => data.len(),
            Self::MouseRelative { .. } => 8,
            Self::RawKey { .. } => 3,
        }
    }

    /// Appends the frame to `dst`, which allocates only if it lacks capacity.
    pub fn encode(&self, dst: &mut BytesMut) {
        dst.reserve(self.encoded_len());
        match self {
            Self::Video {
                keyframe,
                codec,
                timestamp_us,
                display_gen,
                data,
            } => {
                dst.put_u8(VIDEO);
                debug_assert_ne!(*codec, VideoCodec::Av1);
                let keyframe = if *keyframe { FLAG_KEYFRAME } else { 0 };
                let hevc = if *codec == VideoCodec::Hevc {
                    FLAG_HEVC
                } else {
                    0
                };
                dst.put_u8(keyframe | hevc);
                dst.put_u64(*timestamp_us);
                dst.put_u32(*display_gen);
                dst.put_slice(data);
            }
            Self::Audio { timestamp_us, data } => {
                dst.put_u8(AUDIO);
                dst.put_u64(*timestamp_us);
                dst.put_slice(data);
            }
            Self::Mic { data } => {
                dst.put_u8(MIC);
                dst.put_slice(data);
            }
            Self::MouseRelative { dx, dy } => {
                dst.put_u8(MOUSE_REL);
                dst.put_i32(*dx);
                dst.put_i32(*dy);
            }
            Self::RawKey { hid_usage, down } => {
                dst.put_u8(RAW_KEY);
                dst.put_u16(hid_usage.0);
                dst.put_u8(u8::from(*down));
            }
        }
    }

    /// Decodes one whole WebSocket message. Payloads share `src`'s storage.
    pub fn decode(mut src: Bytes) -> Result<Self, ProtoError> {
        let got = src.len();
        let truncated = |needed| move |_| ProtoError::Truncated { needed, got };

        let frame = match src.try_get_u8().map_err(truncated(1))? {
            VIDEO => {
                let flags = src.try_get_u8().map_err(truncated(14))?;
                if flags & !(FLAG_KEYFRAME | FLAG_HEVC) != 0 {
                    return Err(ProtoError::InvalidFlags(flags));
                }
                return Ok(Self::Video {
                    keyframe: flags & FLAG_KEYFRAME != 0,
                    codec: if flags & FLAG_HEVC != 0 {
                        VideoCodec::Hevc
                    } else {
                        VideoCodec::H264
                    },
                    timestamp_us: src.try_get_u64().map_err(truncated(14))?,
                    display_gen: src.try_get_u32().map_err(truncated(14))?,
                    data: src,
                });
            }
            AUDIO => {
                return Ok(Self::Audio {
                    timestamp_us: src.try_get_u64().map_err(truncated(9))?,
                    data: src,
                })
            }
            MIC => return Ok(Self::Mic { data: src }),
            MOUSE_REL => Self::MouseRelative {
                dx: src.try_get_i32().map_err(truncated(9))?,
                dy: src.try_get_i32().map_err(truncated(9))?,
            },
            RAW_KEY => Self::RawKey {
                hid_usage: HidUsage(src.try_get_u16().map_err(truncated(4))?),
                down: match src.try_get_u8().map_err(truncated(4))? {
                    0 => false,
                    1 => true,
                    other => return Err(ProtoError::InvalidKeyState(other)),
                },
            },
            other => return Err(ProtoError::UnknownFrameType(other)),
        };
        if src.has_remaining() {
            return Err(ProtoError::TrailingBytes(src.remaining()));
        }
        Ok(frame)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn samples() -> Vec<(BinaryFrame, Vec<u8>, usize)> {
        vec![
            (
                BinaryFrame::Video {
                    keyframe: true,
                    codec: VideoCodec::H264,
                    timestamp_us: 0x0102,
                    display_gen: 7,
                    data: Bytes::from_static(&[0xAA, 0xBB]),
                },
                vec![1, 1, 0, 0, 0, 0, 0, 0, 1, 2, 0, 0, 0, 7, 0xAA, 0xBB],
                14,
            ),
            (
                BinaryFrame::Video {
                    keyframe: true,
                    codec: VideoCodec::Hevc,
                    timestamp_us: 1,
                    display_gen: 7,
                    data: Bytes::from_static(&[0xAA]),
                },
                vec![1, 3, 0, 0, 0, 0, 0, 0, 0, 1, 0, 0, 0, 7, 0xAA],
                14,
            ),
            (
                BinaryFrame::Video {
                    keyframe: false,
                    codec: VideoCodec::Hevc,
                    timestamp_us: 1,
                    display_gen: 7,
                    data: Bytes::new(),
                },
                vec![1, 2, 0, 0, 0, 0, 0, 0, 0, 1, 0, 0, 0, 7],
                14,
            ),
            (
                BinaryFrame::Audio {
                    timestamp_us: 3,
                    data: Bytes::from_static(&[9]),
                },
                vec![2, 0, 0, 0, 0, 0, 0, 0, 3, 9],
                9,
            ),
            (
                BinaryFrame::Mic {
                    data: Bytes::from_static(&[8]),
                },
                vec![3, 8],
                1,
            ),
            (
                BinaryFrame::MouseRelative { dx: -1, dy: 258 },
                vec![4, 0xFF, 0xFF, 0xFF, 0xFF, 0, 0, 1, 2],
                9,
            ),
            (
                BinaryFrame::RawKey {
                    hid_usage: HidUsage::LEFT_CTRL,
                    down: true,
                },
                vec![5, 0, 0xE0, 1],
                4,
            ),
        ]
    }

    #[test]
    fn matches_documented_layout_both_ways() {
        for (frame, wire, _) in samples() {
            let mut buf = BytesMut::new();
            frame.encode(&mut buf);
            assert_eq!(buf, wire);
            assert_eq!(buf.len(), frame.encoded_len());
            assert_eq!(BinaryFrame::decode(wire.into()), Ok(frame));
        }
    }

    #[test]
    fn every_short_header_is_truncated() {
        for (_, wire, needed) in samples() {
            for got in 0..needed {
                let needed = if got == 0 { 1 } else { needed };
                assert_eq!(
                    BinaryFrame::decode(Bytes::copy_from_slice(&wire[..got])),
                    Err(ProtoError::Truncated { needed, got })
                );
            }
        }
    }

    #[test]
    fn rejects_malformed_frames() {
        for (wire, error) in [
            (&[0x7F][..], ProtoError::UnknownFrameType(0x7F)),
            (&[1, 0x82], ProtoError::InvalidFlags(0x82)),
            (&[1, 0x04], ProtoError::InvalidFlags(0x04)),
            (&[5, 0, 4, 2], ProtoError::InvalidKeyState(2)),
            (&[5, 0, 4, 1, 0], ProtoError::TrailingBytes(1)),
            (
                &[4, 0, 0, 0, 0, 0, 0, 0, 0, 1, 2],
                ProtoError::TrailingBytes(2),
            ),
        ] {
            assert_eq!(
                BinaryFrame::decode(Bytes::copy_from_slice(wire)),
                Err(error)
            );
        }
    }

    #[test]
    fn hot_path_neither_copies_on_decode_nor_reallocates_on_encode() {
        let wire = Bytes::from(vec![3, 1, 2, 3]);
        let payload = wire[1..].as_ptr();
        let Ok(BinaryFrame::Mic { data }) = BinaryFrame::decode(wire) else {
            panic!("expected a mic frame");
        };
        assert_eq!(data.as_ptr(), payload);

        let mut buf = BytesMut::with_capacity(9);
        let storage = buf.as_ptr();
        for dx in 0..100 {
            buf.clear();
            BinaryFrame::MouseRelative { dx, dy: 0 }.encode(&mut buf);
        }
        assert_eq!(buf.as_ptr(), storage);
    }
}
