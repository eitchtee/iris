//! JSON control messages, sent as WebSocket text messages.

use std::ops::{BitAnd, BitOr};

use serde::{Deserialize, Serialize};

use crate::hid::HidUsage;

pub const PROTOCOL_VERSION: u32 = 1;

/// ALPN protocol of the optional QUIC connection.
pub const QUIC_ALPN: &[u8] = b"iris-media-1";
/// What the host answers on QUIC once it has accepted the session token.
pub const QUIC_ATTACHED: &[u8] = b"ok";

/// Feature bits. Unknown bits are kept, so newer peers can still connect.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Capabilities(pub u32);

impl Capabilities {
    pub const GAME_MODE: Self = Self(1 << 0);
    pub const MULTI_MONITOR: Self = Self(1 << 1);
    pub const AUTO_FOLLOW: Self = Self(1 << 2);
    pub const CLIPBOARD: Self = Self(1 << 3);
    pub const FILE_TRANSFER: Self = Self(1 << 4);
    pub const REMOTE_UNLOCK_SAS: Self = Self(1 << 5);
    pub const FULL_HOTKEY_CAPTURE: Self = Self(1 << 6);
    pub const HW_ENCODE: Self = Self(1 << 7);
    pub const AUTO_GAME_MODE: Self = Self(1 << 8);
    pub const AUDIO: Self = Self(1 << 9);
    pub const HOST_AUDIO_MUTE: Self = Self(1 << 10);
    pub const HOST_CURSOR: Self = Self(1 << 11);
    pub const CURSOR_SHAPE: Self = Self(1 << 12);
    /// The host can encode HEVC, for clients that ask with [`ControlMessage::SetVideoCodec`]. Clients
    /// set it if they can decode it.
    pub const HEVC: Self = Self(1 << 13);
    /// Video, sound and mouse movement can also go over QUIC, on the UDP port with the number of the
    /// TCP one.
    pub const QUIC_MEDIA: Self = Self(1 << 14);
    /// The host can stream at other resolutions, for clients that ask with
    /// [`ControlMessage::SetStreamQuality`].
    pub const STREAM_QUALITY: Self = Self(1 << 15);
    /// The host can keep its displays on, for clients that ask with
    /// [`ControlMessage::SetKeepHostAwake`].
    pub const KEEP_AWAKE: Self = Self(1 << 16);
    /// The host has virtual gamepads, for clients that send [`BinaryFrame::Gamepad`]. Older hosts
    /// hang up at it.
    ///
    /// [`BinaryFrame::Gamepad`]: crate::frame::BinaryFrame::Gamepad
    pub const GAMEPAD: Self = Self(1 << 17);
    /// The host can stream at other frame rates, for clients that ask with
    /// [`ControlMessage::SetTargetFps`].
    pub const TARGET_FPS: Self = Self(1 << 18);
    /// The host takes [`ControlMessage::HostAction`].
    pub const HOST_ACTIONS: Self = Self(1 << 19);
    /// The host can black out its own displays, for clients that ask with
    /// [`ControlMessage::SetPrivacyScreen`].
    pub const PRIVACY_SCREEN: Self = Self(1 << 20);
    /// The host can change the resolution of its displays, for clients that ask with
    /// [`ControlMessage::SetPreferredResolution`].
    pub const MATCH_RESOLUTION: Self = Self(1 << 21);
    /// The host plays [`BinaryFrame::Mic`].
    ///
    /// [`BinaryFrame::Mic`]: crate::frame::BinaryFrame::Mic
    pub const MIC: Self = Self(1 << 22);
    /// The host has a virtual audio cable, from which programs there can record what [`Self::MIC`]
    /// plays. Clients don't send a microphone to a host without one.
    pub const MIC_VIRTUAL_DEVICE: Self = Self(1 << 23);
    /// A host sets it while its user allows [`ControlMessage::StartCameraMonitor`]. A client sets it
    /// only for a connection that is meant for that, which gets no desktop.
    pub const CAMERA_MONITOR: Self = Self(1 << 24);
    /// The host takes [`ControlMessage::SetBitrateLimit`].
    pub const BITRATE_LIMIT: Self = Self(1 << 25);
    /// The host takes input from clients that see nothing. A client that sets it asks for exactly
    /// that: the host then sends no displays, video, sound or clipboard.
    pub const REMOTE_CONTROL: Self = Self(1 << 26);

    pub const fn contains(self, other: Self) -> bool {
        self.0 & other.0 == other.0
    }
}

impl BitOr for Capabilities {
    type Output = Self;

    fn bitor(self, rhs: Self) -> Self {
        Self(self.0 | rhs.0)
    }
}

/// Intersection: what both peers support.
impl BitAnd for Capabilities {
    type Output = Self;

    fn bitand(self, rhs: Self) -> Self {
        Self(self.0 & rhs.0)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClientHello {
    pub protocol_version: u32,
    #[serde(with = "base64_bytes")]
    pub public_key: [u8; 32],
    pub device_name: String,
    pub capabilities: Capabilities,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServerHello {
    pub protocol_version: u32,
    #[serde(with = "base64_bytes")]
    pub public_key: [u8; 32],
    pub device_name: String,
    pub capabilities: Capabilities,
    /// `host:port` of where else the host may be reached, best first. Hosts before 0.1.18 leave
    /// it out.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub addresses: Vec<String>,
    /// Of the host's network adapters, as `AA:BB:CC:DD:EE:FF`, to wake it with. Older hosts leave
    /// it out.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub mac_addresses: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ControlMessage {
    ClientHello(ClientHello),
    ServerHello(ServerHello),
    AuthChallenge {
        #[serde(with = "base64_bytes")]
        nonce: [u8; 32],
    },
    AuthResponse {
        #[serde(with = "base64_bytes")]
        signature: [u8; 64],
    },
    PairRequest,
    PairDecision {
        accepted: bool,
    },
    AuthResult {
        status: AuthStatus,
        /// Sent with `accepted`: authorizes HTTP file requests while this session lasts.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        session_token: Option<String>,
        /// Sent with some `rejected`: what to tell the user.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
    },

    DisplayList {
        displays: Vec<DisplayInfo>,
    },
    SelectDisplay {
        display_id: String,
    },
    DisplayChanged {
        display: DisplayInfo,
    },
    SetFollowMode {
        mode: FollowMode,
    },
    /// The client's decoder lost the stream and can only resume at a keyframe.
    RequestKeyframe,
    /// The codec the client would like. Only for hosts with [`Capabilities::HEVC`]. Each video
    /// frame says which one it really has.
    SetVideoCodec {
        codec: VideoCodec,
    },
    /// `Tcp` ends the QUIC connection. `Quic` changes nothing, because attaching one is enough. Only
    /// for hosts with [`Capabilities::QUIC_MEDIA`].
    SetMediaTransport {
        transport: MediaTransport,
    },
    /// How much of the display's resolution the video keeps. Only for hosts with
    /// [`Capabilities::STREAM_QUALITY`].
    SetStreamQuality {
        quality: StreamQuality,
    },
    /// The most pictures a second, one of [`TARGET_FPS`], where [`AUTO_FPS`] leaves it to the
    /// display. Only for hosts with
    /// [`Capabilities::TARGET_FPS`].
    SetTargetFps {
        fps: u32,
    },
    /// The most megabits of video a second, such as those in [`BITRATE_LIMITS`], where
    /// [`AUTO_BITRATE`] leaves it to the host. Only for hosts with [`Capabilities::BITRATE_LIMIT`].
    SetBitrateLimit {
        mbps: u32,
    },
    /// The size in pixels that the client shows the video at. While the session lasts, the streamed
    /// display has the resolution that is closest to it. `0` and `0` give the display its own one
    /// back. Only for hosts with [`Capabilities::MATCH_RESOLUTION`].
    SetPreferredResolution {
        width: u32,
        height: u32,
    },

    SetInputMode {
        mode: InputMode,
    },
    InputEvent {
        event: InputEvent,
    },

    ClipboardUpdate {
        sequence: u64,
        /// [`content_sha256`](crate::auth::content_sha256) of the text or PNG bytes.
        #[serde(with = "base64_bytes")]
        content_hash: [u8; 32],
        content: ClipboardContent,
    },

    DesktopStateChanged {
        state: DesktopState,
    },
    /// Whether a game on the host has taken the mouse for itself. Only for clients with
    /// [`Capabilities::AUTO_GAME_MODE`].
    MouseGrabChanged {
        grabbed: bool,
    },
    /// Ask the host to raise the Secure Attention Sequence (Ctrl+Alt+Del).
    SendSas,
    WakeDisplay,
    /// Only for hosts with [`Capabilities::HOST_ACTIONS`].
    HostAction {
        action: HostAction,
    },
    /// Keep the host's displays on while this session lasts. Only for hosts with
    /// [`Capabilities::KEEP_AWAKE`].
    SetKeepHostAwake {
        enabled: bool,
    },
    /// Black out the host's own displays, but not the video, and block its mouse and keyboard while
    /// this session lasts. Only for hosts with [`Capabilities::PRIVACY_SCREEN`]. A host sends it back
    /// with `false` when someone there has ended it.
    SetPrivacyScreen {
        enabled: bool,
    },

    /// Silence the host's own speakers. Clients still get the sound.
    SetHostAudioMute {
        muted: bool,
    },
    /// Draw the host's own cursor into this client's video.
    SetShowHostCursor {
        show: bool,
    },
    /// What the host's cursor looks like now. Only for clients with
    /// [`Capabilities::CURSOR_SHAPE`].
    CursorShape {
        shape: CursorShape,
    },

    Ping {
        client_ts_us: u64,
    },
    Pong {
        client_ts_us: u64,
        server_ts_us: u64,
    },
    StreamStats {
        fps: f32,
        bitrate_kbps: u32,
        encode_ms: f32,
        codec: VideoCodec,
    },

    /// Client to host: list the cameras. Answered by `Cameras`, or by `Error` if that is not allowed.
    StartCameraMonitor,
    /// Client to host: which cameras and whether the microphone to send from now on.
    SetCameraMonitor {
        camera_ids: Vec<String>,
        listen_mic: bool,
    },
    /// Host to client. [`BinaryFrame::CameraFrame`] refers to a place in this list.
    ///
    /// [`BinaryFrame::CameraFrame`]: crate::frame::BinaryFrame::CameraFrame
    Cameras {
        cameras: Vec<CameraInfo>,
    },
    /// Host to client: why it ends the session, for the client's user.
    Error {
        message: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CameraInfo {
    pub id: String,
    pub name: String,
    /// Of the largest picture that the camera takes. What the host sends can be smaller.
    pub width: u32,
    pub height: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AuthStatus {
    Accepted,
    /// The signature is valid but the host does not know this key yet.
    PairingRequired,
    Rejected,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DisplayInfo {
    pub id: String,
    pub name: String,
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
    pub scale_factor: f32,
    pub is_primary: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FollowMode {
    Off,
    Cursor,
    ActiveWindow,
    Both,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InputMode {
    Desktop,
    Game,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum InputEvent {
    /// Position on the streamed display, from 0.0 to 1.0 on each axis.
    MouseMoveAbs {
        x: f32,
        y: f32,
        /// Generation of the video frame pointed at; the host drops stale ones.
        display_gen: u32,
    },
    MouseButton {
        button: MouseButton,
        down: bool,
    },
    /// Wheel notches; positive is right and up.
    MouseScroll {
        dx: f32,
        dy: f32,
    },
    /// Layout-aware key, as an X11 keysym.
    KeySym {
        keysym: u32,
        down: bool,
    },
    TextInput {
        text: String,
    },
    MouseMoveRel {
        dx: i32,
        dy: i32,
    },
    /// Physical key, independent of layout.
    RawKey {
        hid_usage: HidUsage,
        down: bool,
    },
    ReleaseAllKeys,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MouseButton {
    Left,
    Right,
    Middle,
    Back,
    Forward,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "data", rename_all = "snake_case")]
pub enum ClipboardContent {
    Text(String),
    ImagePng(#[serde(with = "base64_bytes")] Vec<u8>),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DesktopState {
    UserDesktop,
    LockScreen,
    SecureUac,
    Unknown,
}

/// Cursors that every system has, so that clients can show their own.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StandardCursor {
    Arrow,
    IBeam,
    Pointer,
    Crosshair,
    ResizeEw,
    ResizeNs,
    ResizeNesw,
    ResizeNwse,
    Move,
    NotAllowed,
    Wait,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum CursorShape {
    Hidden,
    Standard {
        cursor: StandardCursor,
    },
    Custom {
        hash: u64,
        width: u32,
        height: u32,
        hotspot_x: i32,
        hotspot_y: i32,
        /// Rows from the top, without padding. Alpha is straight, not premultiplied.
        #[serde(with = "base64_bytes")]
        rgba: Vec<u8>,
    },
    /// A `Custom` one that this session has had before.
    Cached {
        hash: u64,
    },
}

impl CursorShape {
    /// The most pixels a `Custom` cursor has on each side.
    pub const MAX_SIDE: u32 = 128;
    /// How many `Custom` cursors both peers remember: those used last.
    pub const REMEMBERED: usize = 64;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VideoCodec {
    H264,
    Hevc,
    Av1,
}

/// What carries video and sound.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MediaTransport {
    /// The WebSocket.
    #[default]
    Tcp,
    Quic,
}

/// How much of the display's resolution the video keeps. It is never scaled up.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StreamQuality {
    /// The fastest.
    #[default]
    Balanced,
    Sharp,
    /// All of it, as far as the video codecs can hold it.
    Native,
}

/// The frame rates that clients can choose from.
pub const TARGET_FPS: [u32; 5] = [AUTO_FPS, 30, 60, 90, 120];
/// As many as the streamed display shows, within limits.
pub const AUTO_FPS: u32 = 0;
/// How every session starts.
pub const DEFAULT_TARGET_FPS: u32 = AUTO_FPS;

/// The bitrate limits that clients offer, in megabits a second.
pub const BITRATE_LIMITS: [u32; 6] = [AUTO_BITRATE, 5, 10, 20, 50, 100];
/// As much as pictures of that size and rate need. How every session starts.
pub const AUTO_BITRATE: u32 = 0;

/// `fps` if clients can choose it, and otherwise the default.
pub fn valid_target_fps(fps: u32) -> u32 {
    if TARGET_FPS.contains(&fps) {
        fps
    } else {
        DEFAULT_TARGET_FPS
    }
}

/// What a client can have the host do with one click.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HostAction {
    /// Locks the screen.
    Lock,
    /// Opens the Task Manager, or the Activity Monitor on macOS.
    TaskManager,
    /// Restarts the computer.
    Restart,
}

/// Bytes as standard padded base64, checking the length of fixed-size arrays.
mod base64_bytes {
    use base64::{prelude::BASE64_STANDARD, Engine};
    use serde::{de::Error, Deserialize, Deserializer, Serializer};

    pub fn serialize<S: Serializer>(bytes: impl AsRef<[u8]>, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&BASE64_STANDARD.encode(bytes))
    }

    pub fn deserialize<'de, D, T>(d: D) -> Result<T, D::Error>
    where
        D: Deserializer<'de>,
        T: TryFrom<Vec<u8>>,
    {
        BASE64_STANDARD
            .decode(String::deserialize(d)?)
            .map_err(D::Error::custom)?
            .try_into()
            .map_err(|_| D::Error::custom("wrong byte length"))
    }
}

#[cfg(test)]
mod tests {
    use serde_json::{json, Value};

    use super::*;

    #[test]
    fn json_shape_is_stable_both_ways() {
        let key = "AQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQE=";
        let display = DisplayInfo {
            id: "d1".into(),
            name: "Left".into(),
            x: -1920,
            y: 0,
            width: 1920,
            height: 1080,
            scale_factor: 1.5,
            is_primary: false,
        };
        let display_json = json!({
            "id": "d1", "name": "Left", "x": -1920, "y": 0,
            "width": 1920, "height": 1080, "scale_factor": 1.5, "is_primary": false
        });
        let input = |event| ControlMessage::InputEvent { event };
        let shape = |shape| ControlMessage::CursorShape { shape };

        let cases: Vec<(ControlMessage, Value)> = vec![
            (
                ControlMessage::ClientHello(ClientHello {
                    protocol_version: PROTOCOL_VERSION,
                    public_key: [1; 32],
                    device_name: "laptop".into(),
                    capabilities: Capabilities::GAME_MODE | Capabilities::CLIPBOARD,
                }),
                json!({"type": "client_hello", "protocol_version": 1, "public_key": key,
                       "device_name": "laptop", "capabilities": 9}),
            ),
            (
                ControlMessage::ServerHello(ServerHello {
                    protocol_version: PROTOCOL_VERSION,
                    public_key: [1; 32],
                    device_name: "desk".into(),
                    capabilities: Capabilities::HW_ENCODE,
                    addresses: Vec::new(),
                    mac_addresses: Vec::new(),
                }),
                json!({"type": "server_hello", "protocol_version": 1, "public_key": key,
                       "device_name": "desk", "capabilities": 128}),
            ),
            (
                ControlMessage::ServerHello(ServerHello {
                    protocol_version: PROTOCOL_VERSION,
                    public_key: [1; 32],
                    device_name: "desk".into(),
                    capabilities: Capabilities::HW_ENCODE,
                    addresses: vec!["192.168.1.50:7890".into(), "100.64.0.2:7890".into()],
                    mac_addresses: vec!["AA:BB:CC:DD:EE:FF".into()],
                }),
                json!({"type": "server_hello", "protocol_version": 1, "public_key": key,
                       "device_name": "desk", "capabilities": 128,
                       "addresses": ["192.168.1.50:7890", "100.64.0.2:7890"],
                       "mac_addresses": ["AA:BB:CC:DD:EE:FF"]}),
            ),
            (
                ControlMessage::AuthChallenge { nonce: [1; 32] },
                json!({"type": "auth_challenge", "nonce": key}),
            ),
            (
                ControlMessage::AuthResponse { signature: [0; 64] },
                json!({"type": "auth_response", "signature": format!("{}==", "A".repeat(86))}),
            ),
            (ControlMessage::PairRequest, json!({"type": "pair_request"})),
            (
                ControlMessage::PairDecision { accepted: true },
                json!({"type": "pair_decision", "accepted": true}),
            ),
            (
                ControlMessage::AuthResult {
                    status: AuthStatus::PairingRequired,
                    session_token: None,
                    reason: None,
                },
                json!({"type": "auth_result", "status": "pairing_required"}),
            ),
            (
                ControlMessage::AuthResult {
                    status: AuthStatus::Rejected,
                    session_token: None,
                    reason: Some("busy".into()),
                },
                json!({"type": "auth_result", "status": "rejected", "reason": "busy"}),
            ),
            (
                ControlMessage::AuthResult {
                    status: AuthStatus::Accepted,
                    session_token: Some("t0k".into()),
                    reason: None,
                },
                json!({"type": "auth_result", "status": "accepted", "session_token": "t0k"}),
            ),
            (
                ControlMessage::SetVideoCodec {
                    codec: VideoCodec::Hevc,
                },
                json!({"type": "set_video_codec", "codec": "hevc"}),
            ),
            (
                ControlMessage::SetMediaTransport {
                    transport: MediaTransport::Tcp,
                },
                json!({"type": "set_media_transport", "transport": "tcp"}),
            ),
            (
                ControlMessage::SetMediaTransport {
                    transport: MediaTransport::Quic,
                },
                json!({"type": "set_media_transport", "transport": "quic"}),
            ),
            (
                ControlMessage::SetStreamQuality {
                    quality: StreamQuality::Balanced,
                },
                json!({"type": "set_stream_quality", "quality": "balanced"}),
            ),
            (
                ControlMessage::SetStreamQuality {
                    quality: StreamQuality::Sharp,
                },
                json!({"type": "set_stream_quality", "quality": "sharp"}),
            ),
            (
                ControlMessage::SetStreamQuality {
                    quality: StreamQuality::Native,
                },
                json!({"type": "set_stream_quality", "quality": "native"}),
            ),
            (
                ControlMessage::SetTargetFps { fps: 120 },
                json!({"type": "set_target_fps", "fps": 120}),
            ),
            (
                ControlMessage::SetBitrateLimit { mbps: 50 },
                json!({"type": "set_bitrate_limit", "mbps": 50}),
            ),
            (
                ControlMessage::SetPreferredResolution {
                    width: 2560,
                    height: 1600,
                },
                json!({"type": "set_preferred_resolution", "width": 2560, "height": 1600}),
            ),
            (
                ControlMessage::HostAction {
                    action: HostAction::Lock,
                },
                json!({"type": "host_action", "action": "lock"}),
            ),
            (
                ControlMessage::HostAction {
                    action: HostAction::TaskManager,
                },
                json!({"type": "host_action", "action": "task_manager"}),
            ),
            (
                ControlMessage::HostAction {
                    action: HostAction::Restart,
                },
                json!({"type": "host_action", "action": "restart"}),
            ),
            (
                ControlMessage::RequestKeyframe,
                json!({"type": "request_keyframe"}),
            ),
            (
                ControlMessage::DisplayList {
                    displays: vec![display.clone()],
                },
                json!({"type": "display_list", "displays": [display_json]}),
            ),
            (
                ControlMessage::SelectDisplay {
                    display_id: "d1".into(),
                },
                json!({"type": "select_display", "display_id": "d1"}),
            ),
            (
                ControlMessage::DisplayChanged { display },
                json!({"type": "display_changed", "display": display_json}),
            ),
            (
                ControlMessage::SetFollowMode {
                    mode: FollowMode::ActiveWindow,
                },
                json!({"type": "set_follow_mode", "mode": "active_window"}),
            ),
            (
                ControlMessage::SetInputMode {
                    mode: InputMode::Game,
                },
                json!({"type": "set_input_mode", "mode": "game"}),
            ),
            (
                input(InputEvent::MouseMoveAbs {
                    x: 0.5,
                    y: 0.25,
                    display_gen: 3,
                }),
                json!({"type": "input_event", "event":
                       {"kind": "mouse_move_abs", "x": 0.5, "y": 0.25, "display_gen": 3}}),
            ),
            (
                input(InputEvent::MouseButton {
                    button: MouseButton::Back,
                    down: true,
                }),
                json!({"type": "input_event", "event":
                       {"kind": "mouse_button", "button": "back", "down": true}}),
            ),
            (
                input(InputEvent::MouseScroll { dx: 0.0, dy: -1.5 }),
                json!({"type": "input_event", "event":
                       {"kind": "mouse_scroll", "dx": 0.0, "dy": -1.5}}),
            ),
            (
                input(InputEvent::KeySym {
                    keysym: 0xE7,
                    down: true,
                }),
                json!({"type": "input_event", "event":
                       {"kind": "key_sym", "keysym": 231, "down": true}}),
            ),
            (
                input(InputEvent::TextInput {
                    text: "olá".into()
                }),
                json!({"type": "input_event", "event": {"kind": "text_input", "text": "olá"}}),
            ),
            (
                input(InputEvent::MouseMoveRel { dx: -4, dy: 2 }),
                json!({"type": "input_event", "event":
                       {"kind": "mouse_move_rel", "dx": -4, "dy": 2}}),
            ),
            (
                input(InputEvent::RawKey {
                    hid_usage: HidUsage::A,
                    down: false,
                }),
                json!({"type": "input_event", "event":
                       {"kind": "raw_key", "hid_usage": 4, "down": false}}),
            ),
            (
                input(InputEvent::ReleaseAllKeys),
                json!({"type": "input_event", "event": {"kind": "release_all_keys"}}),
            ),
            (
                ControlMessage::ClipboardUpdate {
                    sequence: u64::MAX,
                    content_hash: [1; 32],
                    content: ClipboardContent::Text("hi".into()),
                },
                json!({"type": "clipboard_update", "sequence": u64::MAX, "content_hash": key,
                       "content": {"kind": "text", "data": "hi"}}),
            ),
            (
                ControlMessage::ClipboardUpdate {
                    sequence: 1,
                    content_hash: [1; 32],
                    content: ClipboardContent::ImagePng(vec![0x89, b'P', b'N', b'G']),
                },
                json!({"type": "clipboard_update", "sequence": 1, "content_hash": key,
                       "content": {"kind": "image_png", "data": "iVBORw=="}}),
            ),
            (
                ControlMessage::DesktopStateChanged {
                    state: DesktopState::SecureUac,
                },
                json!({"type": "desktop_state_changed", "state": "secure_uac"}),
            ),
            (
                ControlMessage::MouseGrabChanged { grabbed: true },
                json!({"type": "mouse_grab_changed", "grabbed": true}),
            ),
            (ControlMessage::SendSas, json!({"type": "send_sas"})),
            (ControlMessage::WakeDisplay, json!({"type": "wake_display"})),
            (
                ControlMessage::SetKeepHostAwake { enabled: true },
                json!({"type": "set_keep_host_awake", "enabled": true}),
            ),
            (
                ControlMessage::SetPrivacyScreen { enabled: true },
                json!({"type": "set_privacy_screen", "enabled": true}),
            ),
            (
                ControlMessage::SetHostAudioMute { muted: true },
                json!({"type": "set_host_audio_mute", "muted": true}),
            ),
            (
                ControlMessage::SetShowHostCursor { show: true },
                json!({"type": "set_show_host_cursor", "show": true}),
            ),
            (
                shape(CursorShape::Hidden),
                json!({"type": "cursor_shape", "shape": {"kind": "hidden"}}),
            ),
            (
                shape(CursorShape::Standard {
                    cursor: StandardCursor::IBeam,
                }),
                json!({"type": "cursor_shape", "shape": {"kind": "standard", "cursor": "i_beam"}}),
            ),
            (
                shape(CursorShape::Standard {
                    cursor: StandardCursor::ResizeNwse,
                }),
                json!({"type": "cursor_shape", "shape":
                       {"kind": "standard", "cursor": "resize_nwse"}}),
            ),
            (
                shape(CursorShape::Custom {
                    hash: u64::MAX,
                    width: 1,
                    height: 1,
                    hotspot_x: 0,
                    hotspot_y: -1,
                    rgba: vec![1, 1, 1, 1],
                }),
                json!({"type": "cursor_shape", "shape":
                       {"kind": "custom", "hash": u64::MAX, "width": 1, "height": 1,
                        "hotspot_x": 0, "hotspot_y": -1, "rgba": "AQEBAQ=="}}),
            ),
            (
                shape(CursorShape::Cached { hash: 7 }),
                json!({"type": "cursor_shape", "shape": {"kind": "cached", "hash": 7}}),
            ),
            (
                ControlMessage::Ping { client_ts_us: 5 },
                json!({"type": "ping", "client_ts_us": 5}),
            ),
            (
                ControlMessage::Pong {
                    client_ts_us: 5,
                    server_ts_us: 6,
                },
                json!({"type": "pong", "client_ts_us": 5, "server_ts_us": 6}),
            ),
            (
                ControlMessage::StreamStats {
                    fps: 60.0,
                    bitrate_kbps: 20_000,
                    encode_ms: 2.5,
                    codec: VideoCodec::H264,
                },
                json!({"type": "stream_stats", "fps": 60.0, "bitrate_kbps": 20000,
                       "encode_ms": 2.5, "codec": "h264"}),
            ),
            (
                ControlMessage::StartCameraMonitor,
                json!({"type": "start_camera_monitor"}),
            ),
            (
                ControlMessage::SetCameraMonitor {
                    camera_ids: vec!["c1".into()],
                    listen_mic: true,
                },
                json!({"type": "set_camera_monitor", "camera_ids": ["c1"], "listen_mic": true}),
            ),
            (
                ControlMessage::Cameras {
                    cameras: vec![CameraInfo {
                        id: "c1".into(),
                        name: "Webcam".into(),
                        width: 1280,
                        height: 720,
                    }],
                },
                json!({"type": "cameras", "cameras":
                       [{"id": "c1", "name": "Webcam", "width": 1280, "height": 720}]}),
            ),
            (
                ControlMessage::Error {
                    message: "No".into(),
                },
                json!({"type": "error", "message": "No"}),
            ),
        ];

        for (message, wire) in cases {
            assert_eq!(serde_json::to_value(&message).unwrap(), wire);
            let parsed: ControlMessage = serde_json::from_str(&wire.to_string()).unwrap();
            assert_eq!(parsed, message);
        }
    }

    #[test]
    fn rejects_malformed_messages() {
        for wire in [
            r#"{"type":"no_such_message"}"#,
            r#"{"type":"auth_challenge","nonce":"AQE="}"#,
            r#"{"type":"auth_challenge","nonce":"not base64!"}"#,
            r#"{"type":"select_display"}"#,
        ] {
            assert!(
                serde_json::from_str::<ControlMessage>(wire).is_err(),
                "{wire}"
            );
        }
    }

    #[test]
    fn frame_rates_nobody_can_choose_become_the_default() {
        for (asked, fps) in [
            (30, 30),
            (90, 90),
            (120, 120),
            (AUTO_FPS, AUTO_FPS),
            (45, AUTO_FPS),
            (u32::MAX, AUTO_FPS),
        ] {
            assert_eq!(valid_target_fps(asked), fps);
        }
    }

    #[test]
    fn capability_negotiation_keeps_only_shared_bits() {
        let host = Capabilities::GAME_MODE | Capabilities::CLIPBOARD | Capabilities(1 << 31);
        let client = Capabilities::CLIPBOARD | Capabilities::AUTO_FOLLOW;
        assert_eq!(host & client, Capabilities::CLIPBOARD);
        assert!(host.contains(Capabilities::GAME_MODE | Capabilities::CLIPBOARD));
        assert!(!host.contains(client));
    }
}
