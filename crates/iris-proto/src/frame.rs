//! Binary WebSocket frames for high-frequency streams. Integers are big-endian.

use bytes::{Buf, BufMut, Bytes, BytesMut};

use crate::{hid::HidUsage, protocol::VideoCodec, ProtoError};

const VIDEO: u8 = 0x01;
const AUDIO: u8 = 0x02;
const MIC: u8 = 0x03;
const MOUSE_REL: u8 = 0x04;
const RAW_KEY: u8 = 0x05;
const GAMEPAD: u8 = 0x06;
const GAMEPAD_RUMBLE: u8 = 0x07;
const CAMERA_FRAME: u8 = 0x09;
const HOST_MIC: u8 = 0x0A;

const FLAG_KEYFRAME: u8 = 0x01;
const FLAG_HEVC: u8 = 0x02;

/// How many gamepads a session can have. Their indexes start at 0.
pub const MAX_GAMEPADS: u8 = 4;

/// Bits of [`GamepadState::buttons`], the same as in XInput.
pub mod gamepad_buttons {
    pub const DPAD_UP: u16 = 0x0001;
    pub const DPAD_DOWN: u16 = 0x0002;
    pub const DPAD_LEFT: u16 = 0x0004;
    pub const DPAD_RIGHT: u16 = 0x0008;
    pub const START: u16 = 0x0010;
    pub const BACK: u16 = 0x0020;
    /// Pressing the left stick.
    pub const LEFT_THUMB: u16 = 0x0040;
    /// Pressing the right stick.
    pub const RIGHT_THUMB: u16 = 0x0080;
    pub const LEFT_SHOULDER: u16 = 0x0100;
    pub const RIGHT_SHOULDER: u16 = 0x0200;
    pub const GUIDE: u16 = 0x0400;
    pub const A: u16 = 0x1000;
    pub const B: u16 = 0x2000;
    pub const X: u16 = 0x4000;
    pub const Y: u16 = 0x8000;
}

/// Everything that is held on an Xbox 360 gamepad. The default is nothing.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct GamepadState {
    /// Of [`gamepad_buttons`].
    pub buttons: u16,
    pub left_trigger: u8,
    pub right_trigger: u8,
    /// Positive is right.
    pub lx: i16,
    /// Positive is up.
    pub ly: i16,
    pub rx: i16,
    pub ry: i16,
}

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
    /// Client to host: 48 kHz mono `i16` samples, little-endian. Only for hosts with
    /// [`Capabilities::MIC`].
    ///
    /// [`Capabilities::MIC`]: crate::protocol::Capabilities::MIC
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
    /// Client to host. Only for hosts with [`Capabilities::GAMEPAD`].
    ///
    /// [`Capabilities::GAMEPAD`]: crate::protocol::Capabilities::GAMEPAD
    Gamepad {
        /// Below [`MAX_GAMEPADS`].
        index: u8,
        state: GamepadState,
    },
    /// Host to client: how fast the motors run from now on.
    GamepadRumble {
        index: u8,
        /// The heavy motor.
        low_freq: u16,
        /// The light motor.
        high_freq: u16,
    },
    /// Host to client: a whole picture of one camera.
    CameraFrame {
        /// The place of the camera in [`ControlMessage::Cameras`].
        ///
        /// [`ControlMessage::Cameras`]: crate::protocol::ControlMessage::Cameras
        index: u8,
        jpeg: Bytes,
    },
    /// Host to client: the host's microphone, in the format of [`Self::Mic`].
    HostMic {
        data: Bytes,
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
            Self::Gamepad { .. } => 13,
            Self::GamepadRumble { .. } => 5,
            Self::CameraFrame { jpeg, .. } => 1 + jpeg.len(),
            Self::HostMic { data } => data.len(),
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
            Self::Gamepad { index, state } => {
                dst.put_u8(GAMEPAD);
                dst.put_u8(*index);
                dst.put_u16(state.buttons);
                dst.put_u8(state.left_trigger);
                dst.put_u8(state.right_trigger);
                for axis in [state.lx, state.ly, state.rx, state.ry] {
                    dst.put_i16(axis);
                }
            }
            Self::GamepadRumble {
                index,
                low_freq,
                high_freq,
            } => {
                dst.put_u8(GAMEPAD_RUMBLE);
                dst.put_u8(*index);
                dst.put_u16(*low_freq);
                dst.put_u16(*high_freq);
            }
            Self::CameraFrame { index, jpeg } => {
                dst.put_u8(CAMERA_FRAME);
                dst.put_u8(*index);
                dst.put_slice(jpeg);
            }
            Self::HostMic { data } => {
                dst.put_u8(HOST_MIC);
                dst.put_slice(data);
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
            CAMERA_FRAME => {
                return Ok(Self::CameraFrame {
                    index: src.try_get_u8().map_err(truncated(2))?,
                    jpeg: src,
                })
            }
            HOST_MIC => return Ok(Self::HostMic { data: src }),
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
            GAMEPAD => Self::Gamepad {
                index: src.try_get_u8().map_err(truncated(14))?,
                state: GamepadState {
                    buttons: src.try_get_u16().map_err(truncated(14))?,
                    left_trigger: src.try_get_u8().map_err(truncated(14))?,
                    right_trigger: src.try_get_u8().map_err(truncated(14))?,
                    lx: src.try_get_i16().map_err(truncated(14))?,
                    ly: src.try_get_i16().map_err(truncated(14))?,
                    rx: src.try_get_i16().map_err(truncated(14))?,
                    ry: src.try_get_i16().map_err(truncated(14))?,
                },
            },
            GAMEPAD_RUMBLE => Self::GamepadRumble {
                index: src.try_get_u8().map_err(truncated(6))?,
                low_freq: src.try_get_u16().map_err(truncated(6))?,
                high_freq: src.try_get_u16().map_err(truncated(6))?,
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
            (
                BinaryFrame::Gamepad {
                    index: 3,
                    state: GamepadState {
                        buttons: gamepad_buttons::Y | gamepad_buttons::DPAD_UP,
                        left_trigger: 1,
                        right_trigger: 255,
                        lx: i16::MIN,
                        ly: i16::MAX,
                        rx: -2,
                        ry: 258,
                    },
                },
                vec![
                    6, 3, 0x80, 1, 1, 0xFF, 0x80, 0, 0x7F, 0xFF, 0xFF, 0xFE, 1, 2,
                ],
                14,
            ),
            (
                BinaryFrame::GamepadRumble {
                    index: 1,
                    low_freq: 0x0102,
                    high_freq: u16::MAX,
                },
                vec![7, 1, 1, 2, 0xFF, 0xFF],
                6,
            ),
            (
                BinaryFrame::CameraFrame {
                    index: 2,
                    jpeg: Bytes::from_static(&[0xFF, 0xD8]),
                },
                vec![9, 2, 0xFF, 0xD8],
                2,
            ),
            (
                BinaryFrame::HostMic {
                    data: Bytes::from_static(&[8]),
                },
                vec![10, 8],
                1,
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
            (&[6; 15], ProtoError::TrailingBytes(1)),
            (&[7; 8], ProtoError::TrailingBytes(2)),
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
