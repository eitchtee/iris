//! The JSON that crosses the border to Kotlin.

use base64::{prelude::BASE64_STANDARD, Engine};
use iris_proto::protocol::*;
use serde::{Deserialize, Serialize};

use crate::client::{normalize_address, ClientCommand, ClientError, ClientEvent};
use crate::client::{ConnectOptions, MediaTransportPref, StreamStats};
use iris_proto::auth::DeviceIdentity;

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionConfig {
    /// Best first.
    addresses: Vec<String>,
    device_name: String,
    /// SHA-256 of the certificate, in hex. Missing for a host that is new.
    #[serde(default)]
    pinned_cert: Option<String>,
    #[serde(default)]
    media_transport: MediaTransportPref,
    /// Whether this device can decode HEVC.
    #[serde(default)]
    hevc: bool,
    #[serde(default)]
    camera_monitor: bool,
    #[serde(default)]
    remote_control: bool,
}

impl SessionConfig {
    pub fn options(self, identity: DeviceIdentity) -> Result<ConnectOptions, String> {
        // A pin that can't be read must not turn into trust in whatever answers.
        let pinned_cert = match self.pinned_cert {
            Some(hex) => Some(from_hex(&hex).ok_or("pinnedCert is not a SHA-256 in hex")?),
            None => None,
        };
        let addresses = self.addresses.iter().map(|a| normalize_address(a));
        let mut addresses = addresses
            .collect::<Result<Vec<_>, ClientError>>()
            .map_err(|error| error.to_string())?;
        if pinned_cert.is_none() {
            // Nothing would tell the host from others that answer.
            addresses.truncate(1);
        }
        Ok(ConnectOptions {
            addresses,
            identity,
            device_name: self.device_name,
            pinned_cert,
            media_transport: self.media_transport,
            hevc: self.hevc,
            camera_monitor: self.camera_monitor,
            remote_control: self.remote_control,
        })
    }
}

fn to_hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn from_hex(hex: &str) -> Option<[u8; 32]> {
    if hex.len() != 64 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let mut bytes = [0; 32];
    for (index, byte) in bytes.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&hex[2 * index..2 * index + 2], 16).ok()?;
    }
    Some(bytes)
}

#[derive(Debug, PartialEq, Deserialize)]
#[serde(
    tag = "type",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
enum Control {
    SelectDisplay {
        display_id: String,
    },
    SetFollowMode {
        mode: FollowMode,
    },
    SetVideoCodec {
        codec: VideoCodec,
    },
    SetStreamQuality {
        quality: StreamQuality,
    },
    SetMediaTransport {
        transport: MediaTransportPref,
    },
    SetInputMode {
        mode: InputMode,
    },
    SetKeepHostAwake {
        enabled: bool,
    },
    SetTargetFps {
        fps: u32,
    },
    SetBitrateLimit {
        mbps: u32,
    },
    SetPreferredResolution {
        width: u32,
        height: u32,
    },
    HostAction {
        action: HostAction,
    },
    SetPrivacyScreen {
        enabled: bool,
    },
    SetHostAudioMute {
        muted: bool,
    },
    SetShowHostCursor {
        show: bool,
    },
    /// Has one of the two.
    ClipboardUpdate {
        text: Option<String>,
        png_base64: Option<String>,
    },
    SetCameraMonitor {
        camera_ids: Vec<String>,
        listen_mic: bool,
    },
    RequestKeyframe,
    SendSas,
    WakeDisplay,
}

#[derive(Debug, PartialEq)]
pub enum Request {
    Command(ClientCommand),
    /// Still has to pass the clipboard guard.
    Clipboard(ClipboardContent),
}

pub fn parse_control(json: &str) -> Result<Request, String> {
    let control = serde_json::from_str(json).map_err(|error| error.to_string())?;
    Ok(Request::Command(match control {
        Control::SelectDisplay { display_id } => ClientCommand::SelectDisplay(display_id),
        Control::SetFollowMode { mode } => ClientCommand::SetFollowMode(mode),
        Control::SetVideoCodec { codec } => ClientCommand::SetVideoCodec(codec),
        Control::SetStreamQuality { quality } => ClientCommand::SetStreamQuality(quality),
        Control::SetMediaTransport { transport } => ClientCommand::SetMediaTransport(transport),
        Control::SetInputMode { mode } => ClientCommand::SetInputMode(mode),
        Control::SetKeepHostAwake { enabled } => ClientCommand::SetKeepHostAwake(enabled),
        Control::SetTargetFps { fps } => ClientCommand::SetTargetFps(fps),
        Control::SetBitrateLimit { mbps } => ClientCommand::SetBitrateLimit(mbps),
        Control::SetPreferredResolution { width, height } => {
            ClientCommand::SetPreferredResolution { width, height }
        }
        Control::HostAction { action } => ClientCommand::HostAction(action),
        Control::SetPrivacyScreen { enabled } => ClientCommand::SetPrivacyScreen(enabled),
        Control::SetHostAudioMute { muted } => ClientCommand::SetHostAudioMute(muted),
        Control::SetShowHostCursor { show } => ClientCommand::SetShowHostCursor(show),
        Control::SetCameraMonitor {
            camera_ids,
            listen_mic,
        } => ClientCommand::SetCameraMonitor {
            camera_ids,
            listen_mic,
        },
        Control::RequestKeyframe => ClientCommand::RequestKeyframe,
        Control::SendSas => ClientCommand::SendSas,
        Control::WakeDisplay => ClientCommand::WakeDisplay,
        Control::ClipboardUpdate { text, png_base64 } => {
            return Ok(Request::Clipboard(match (text, png_base64) {
                (Some(text), None) => ClipboardContent::Text(text),
                (None, Some(png)) => {
                    let png = BASE64_STANDARD.decode(png).map_err(|e| e.to_string())?;
                    ClipboardContent::ImagePng(png)
                }
                _ => return Err("clipboardUpdate needs either text or pngBase64".into()),
            }))
        }
    }))
}

/// Display and camera details and cursor shapes look as they do on the wire.
#[derive(Debug, Serialize)]
#[serde(
    tag = "type",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum Event {
    PairingRequired {
        host_name: String,
        host_id: String,
    },
    Connected {
        name: String,
        address: String,
        advertised_addresses: Vec<String>,
        mac_addresses: Vec<String>,
        device_id: String,
        capabilities: u32,
        cert_sha256: String,
    },
    Displays {
        displays: Vec<DisplayInfo>,
        /// The one that is streamed, once the host has said so.
        streamed: Option<String>,
    },
    Stats {
        fps: f32,
        bitrate_kbps: u32,
        encode_ms: f32,
        rtt_ms: Option<f32>,
        codec: VideoCodec,
        transport: MediaTransport,
        /// Of the streamed display. The video can be smaller.
        width: u32,
        height: u32,
    },
    Transport {
        transport: MediaTransport,
    },
    Clipboard {
        text: Option<String>,
        png_base64: Option<String>,
    },
    DesktopState {
        state: DesktopState,
    },
    MouseGrabChanged {
        grabbed: bool,
    },
    PrivacyScreenEnded,
    CursorShape {
        shape: CursorShape,
    },
    GamepadRumble {
        index: u8,
        low_freq: u16,
        high_freq: u16,
    },
    Cameras {
        cameras: Vec<CameraInfo>,
    },
    /// The link was lost, and `connected` follows once a retry succeeds.
    Error {
        attempt: u32,
        reason: String,
    },
    /// Always the last one.
    Disconnected {
        reason: String,
    },
}

impl Event {
    pub fn clipboard(content: ClipboardContent) -> Self {
        let (text, png_base64) = match content {
            ClipboardContent::Text(text) => (Some(text), None),
            ClipboardContent::ImagePng(png) => (None, Some(BASE64_STANDARD.encode(png))),
        };
        Self::Clipboard { text, png_base64 }
    }

    pub fn to_json(&self) -> String {
        serde_json::to_string(self).expect("events have only string keys")
    }
}

/// Puts together what the host tells in separate messages.
#[derive(Default)]
pub struct SessionState {
    displays: Vec<DisplayInfo>,
    streamed: Option<String>,
    rtt_ms: Option<f32>,
    transport: MediaTransport,
}

impl SessionState {
    /// `None` for what Kotlin gets in other ways or later.
    pub fn event(&mut self, event: ClientEvent) -> Option<Event> {
        Some(match event {
            ClientEvent::VideoFrame(_)
            | ClientEvent::AudioPacket { .. }
            | ClientEvent::CameraFrame { .. }
            | ClientEvent::HostMic(_)
            | ClientEvent::ClipboardUpdate(_) => return None,
            ClientEvent::Pong { rtt_ms } => {
                self.rtt_ms = Some(rtt_ms);
                return None;
            }
            ClientEvent::AwaitingApproval { host_name, host_id } => Event::PairingRequired {
                host_name,
                host_id: host_id.to_string(),
            },
            ClientEvent::Connected(host) => {
                *self = Self::default();
                Event::Connected {
                    name: host.name,
                    address: host.address,
                    advertised_addresses: host.advertised_addresses,
                    mac_addresses: host.mac_addresses,
                    device_id: host.device_id.to_string(),
                    capabilities: host.capabilities.0,
                    cert_sha256: to_hex(&host.cert_sha256),
                }
            }
            ClientEvent::DisplayList(displays) => {
                self.displays = displays;
                self.displays()
            }
            ClientEvent::DisplayChanged(display) => {
                self.streamed = Some(display.id.clone());
                match self.displays.iter_mut().find(|d| d.id == display.id) {
                    Some(known) => *known = display,
                    None => self.displays.push(display),
                }
                self.displays()
            }
            ClientEvent::StreamStats(StreamStats {
                fps,
                bitrate_kbps,
                encode_ms,
                codec,
            }) => {
                let display = self.displays.iter().find(|d| match &self.streamed {
                    Some(id) => d.id == *id,
                    None => d.is_primary,
                });
                let (width, height) = display.map_or((0, 0), |d| (d.width, d.height));
                Event::Stats {
                    fps,
                    bitrate_kbps,
                    encode_ms,
                    rtt_ms: self.rtt_ms,
                    codec,
                    transport: self.transport,
                    width,
                    height,
                }
            }
            ClientEvent::MediaTransport(transport) => {
                self.transport = transport;
                Event::Transport { transport }
            }
            ClientEvent::DesktopStateChanged(state) => Event::DesktopState { state },
            ClientEvent::MouseGrabChanged(grabbed) => Event::MouseGrabChanged { grabbed },
            ClientEvent::PrivacyScreenEnded => Event::PrivacyScreenEnded,
            ClientEvent::Cameras(cameras) => Event::Cameras { cameras },
            ClientEvent::CursorShape(shape) => Event::CursorShape { shape },
            ClientEvent::GamepadRumble {
                index,
                low_freq,
                high_freq,
            } => Event::GamepadRumble {
                index,
                low_freq,
                high_freq,
            },
            ClientEvent::Reconnecting { attempt, reason } => Event::Error { attempt, reason },
            ClientEvent::Disconnected(reason) => Event::Disconnected { reason },
        })
    }

    fn displays(&self) -> Event {
        Event::Displays {
            displays: self.displays.clone(),
            streamed: self.streamed.clone(),
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::{json, Value};

    use super::*;
    use crate::client::ConnectedHost;

    #[test]
    fn controls_become_commands() {
        for (json, command) in [
            (
                json!({"type": "selectDisplay", "displayId": "d1"}),
                ClientCommand::SelectDisplay("d1".into()),
            ),
            (
                json!({"type": "setFollowMode", "mode": "active_window"}),
                ClientCommand::SetFollowMode(FollowMode::ActiveWindow),
            ),
            (
                json!({"type": "setVideoCodec", "codec": "hevc"}),
                ClientCommand::SetVideoCodec(VideoCodec::Hevc),
            ),
            (
                json!({"type": "setStreamQuality", "quality": "native"}),
                ClientCommand::SetStreamQuality(StreamQuality::Native),
            ),
            (
                json!({"type": "setMediaTransport", "transport": "auto"}),
                ClientCommand::SetMediaTransport(MediaTransportPref::Auto),
            ),
            (
                json!({"type": "setInputMode", "mode": "game"}),
                ClientCommand::SetInputMode(InputMode::Game),
            ),
            (
                json!({"type": "setKeepHostAwake", "enabled": true}),
                ClientCommand::SetKeepHostAwake(true),
            ),
            (
                json!({"type": "setTargetFps", "fps": 90}),
                ClientCommand::SetTargetFps(90),
            ),
            (
                json!({"type": "setBitrateLimit", "mbps": 50}),
                ClientCommand::SetBitrateLimit(50),
            ),
            (
                json!({"type": "setPreferredResolution", "width": 2960, "height": 1848}),
                ClientCommand::SetPreferredResolution {
                    width: 2960,
                    height: 1848,
                },
            ),
            (
                json!({"type": "hostAction", "action": "task_manager"}),
                ClientCommand::HostAction(HostAction::TaskManager),
            ),
            (
                json!({"type": "setPrivacyScreen", "enabled": true}),
                ClientCommand::SetPrivacyScreen(true),
            ),
            (
                json!({"type": "setHostAudioMute", "muted": true}),
                ClientCommand::SetHostAudioMute(true),
            ),
            (
                json!({"type": "setShowHostCursor", "show": false}),
                ClientCommand::SetShowHostCursor(false),
            ),
            (
                json!({"type": "setCameraMonitor", "cameraIds": ["a"], "listenMic": true}),
                ClientCommand::SetCameraMonitor {
                    camera_ids: vec!["a".into()],
                    listen_mic: true,
                },
            ),
            (
                json!({"type": "requestKeyframe"}),
                ClientCommand::RequestKeyframe,
            ),
            (json!({"type": "sendSas"}), ClientCommand::SendSas),
            (json!({"type": "wakeDisplay"}), ClientCommand::WakeDisplay),
        ] {
            assert_eq!(
                parse_control(&json.to_string()),
                Ok(Request::Command(command))
            );
        }
        for (json, content) in [
            (
                json!({"type": "clipboardUpdate", "text": "a"}),
                ClipboardContent::Text("a".into()),
            ),
            (
                json!({"type": "clipboardUpdate", "pngBase64": "AQI="}),
                ClipboardContent::ImagePng(vec![1, 2]),
            ),
        ] {
            assert_eq!(
                parse_control(&json.to_string()),
                Ok(Request::Clipboard(content))
            );
        }
        for json in ["{", r#"{"type":"nope"}"#, r#"{"type":"clipboardUpdate"}"#] {
            assert!(parse_control(json).is_err(), "{json}");
        }
    }

    fn options(config: Value) -> Result<ConnectOptions, String> {
        let config: SessionConfig = serde_json::from_value(config).unwrap();
        config.options(DeviceIdentity::generate())
    }

    #[test]
    fn only_a_pinned_host_is_looked_for_at_several_addresses() {
        let addresses = ["10.0.0.2", "desk.ts.net:9000"];
        let new = options(json!({"addresses": addresses, "deviceName": "phone"})).unwrap();
        assert_eq!(new.addresses, ["10.0.0.2:7890"]);
        assert_eq!(new.pinned_cert, None);

        let hex = "0a".repeat(32);
        let saved = json!({
            "addresses": addresses, "deviceName": "phone", "pinnedCert": hex,
            "mediaTransport": "tcp", "hevc": true, "cameraMonitor": true
        });
        let saved = options(saved).unwrap();
        assert_eq!(saved.addresses, ["10.0.0.2:7890", "desk.ts.net:9000"]);
        assert_eq!(saved.pinned_cert, Some([10; 32]));
        assert_eq!(to_hex(&[10; 32]), hex);
        assert_eq!(saved.media_transport, MediaTransportPref::Tcp);
        assert!(saved.hevc && saved.camera_monitor && !new.camera_monitor);
    }

    #[test]
    fn bad_configurations_are_refused() {
        for (addresses, pin) in [
            (json!(["a b"]), json!(null)),
            (json!(["10.0.0.2"]), json!("")),
            (json!(["10.0.0.2"]), json!("zz".repeat(32))),
            (json!(["10.0.0.2"]), json!("é".repeat(32))),
        ] {
            let config = json!({"addresses": addresses, "deviceName": "", "pinnedCert": pin});
            assert!(options(config.clone()).is_err(), "{config}");
        }
    }

    fn json(event: Option<Event>) -> Value {
        serde_json::from_str(&event.unwrap().to_json()).unwrap()
    }

    #[test]
    fn a_connected_host_looks_as_kotlin_expects_it() {
        let device_id = DeviceIdentity::generate().device_id();
        let host = ClientEvent::Connected(ConnectedHost {
            name: "desk".into(),
            address: "10.0.0.2:7890".into(),
            advertised_addresses: vec!["10.0.0.3:7890".into()],
            mac_addresses: vec!["AA:BB:CC:DD:EE:FF".into()],
            device_id,
            capabilities: Default::default(),
            cert_sha256: [10; 32],
            session_token: None,
        });
        assert_eq!(
            json(SessionState::default().event(host)),
            json!({"type": "connected", "name": "desk", "address": "10.0.0.2:7890",
                   "advertisedAddresses": ["10.0.0.3:7890"], "macAddresses": ["AA:BB:CC:DD:EE:FF"],
                   "deviceId": device_id.to_string(), "capabilities": 0,
                   "certSha256": "0a".repeat(32)})
        );
    }

    #[test]
    fn rumble_looks_as_kotlin_expects_it() {
        let rumble = ClientEvent::GamepadRumble {
            index: 1,
            low_freq: 65535,
            high_freq: 3,
        };
        assert_eq!(
            json(SessionState::default().event(rumble)),
            json!({"type": "gamepadRumble", "index": 1, "lowFreq": 65535, "highFreq": 3})
        );
    }

    #[test]
    fn cameras_look_as_kotlin_expects_them() {
        let camera = CameraInfo {
            id: "a".into(),
            name: "Webcam".into(),
            width: 1280,
            height: 720,
        };
        let cameras = ClientEvent::Cameras(vec![camera]);
        let camera = json!({"id": "a", "name": "Webcam", "width": 1280, "height": 720});
        assert_eq!(
            json(SessionState::default().event(cameras)),
            json!({"type": "cameras", "cameras": [camera]})
        );
    }

    #[test]
    fn stats_bring_together_what_is_known_of_the_stream() {
        let display = |id: &str, width, is_primary| DisplayInfo {
            id: id.into(),
            name: id.into(),
            x: 0,
            y: 0,
            width,
            height: 1080,
            scale_factor: 1.0,
            is_primary,
        };
        let stats = ClientEvent::StreamStats(StreamStats {
            fps: 60.0,
            bitrate_kbps: 8000,
            encode_ms: 2.5,
            codec: VideoCodec::Hevc,
        });
        let mut state = SessionState::default();
        let list = vec![display("left", 1920, true), display("right", 2560, false)];
        state.event(ClientEvent::DisplayList(list));
        assert_eq!(json(state.event(stats.clone()))["width"], 1920);

        state.event(ClientEvent::DisplayChanged(display("right", 3840, false)));
        state.event(ClientEvent::MediaTransport(MediaTransport::Quic));
        assert!(state.event(ClientEvent::Pong { rtt_ms: 4.0 }).is_none());
        assert_eq!(
            json(state.event(stats)),
            json!({
                "type": "stats", "fps": 60.0, "bitrateKbps": 8000, "encodeMs": 2.5, "rttMs": 4.0,
                "codec": "hevc", "transport": "quic", "width": 3840, "height": 1080
            })
        );
    }
}
