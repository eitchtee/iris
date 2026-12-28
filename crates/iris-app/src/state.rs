//! Persisted settings and UI state that needs no window to test.

use std::fs;
use std::io::{self, ErrorKind, Write};
use std::net::IpAddr;
use std::path::{Path, PathBuf};

pub use iris_host::self_install::ServiceState;
use iris_host::ActiveSessionInfo;
use iris_input_capture::CaptureMode;
use iris_proto::auth::{DeviceId, DeviceIdentity};
use iris_proto::protocol::{
    Capabilities, DesktopState, DisplayInfo, FollowMode, InputMode, MediaTransport, StreamQuality,
    VideoCodec, AUTO_BITRATE, DEFAULT_TARGET_FPS,
};
use serde::{de::DeserializeOwned, Deserialize, Serialize};

use crate::client::ClientEvent;
use crate::integration::DiscoveredHostInfo;

pub const DEFAULT_PORT: u16 = 7890;
/// Ends the names of discovered hosts that are reached over Tailscale.
pub const TAILSCALE_SUFFIX: &str = " (Tailscale)";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct AppConfig {
    /// Port this device listens on while sharing.
    pub host_port: u16,
    /// Whether opening the app resumes sharing.
    #[serde(default)]
    pub auto_share: bool,
    /// Whether paired devices may use the cameras and the microphone of this one.
    #[serde(default)]
    pub allow_camera_monitor: bool,
    /// Whether closing the main window leaves the app running in the tray.
    #[serde(default = "default_true")]
    pub close_to_tray: bool,
    /// Whether signing in starts the app in the background, see `autostart`.
    #[serde(default)]
    pub start_on_login: bool,
    /// Whether opening the app leaves its main window to the tray.
    #[serde(default)]
    pub start_minimized: bool,
    /// Whether opening the app looks for a newer version, see `updater`.
    #[serde(default = "default_true")]
    pub check_for_updates: bool,
}

fn default_true() -> bool {
    true
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            host_port: DEFAULT_PORT,
            auto_share: false,
            allow_camera_monitor: false,
            close_to_tray: true,
            start_on_login: false,
            start_minimized: false,
            check_for_updates: true,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HostOs {
    #[serde(rename = "macos")]
    MacOs,
    Windows,
}

impl HostOs {
    pub fn label(self) -> &'static str {
        match self {
            Self::MacOs => "macOS",
            Self::Windows => "Windows",
        }
    }
}

/// Which codec the user wants a host's video in.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VideoCodecPref {
    #[default]
    Auto,
    H264,
    Hevc,
}

impl VideoCodecPref {
    /// The codec to ask the host for, given what both peers support.
    pub fn resolve(self, both: Capabilities) -> VideoCodec {
        match self {
            Self::Auto | Self::Hevc if both.contains(Capabilities::HEVC) => VideoCodec::Hevc,
            _ => VideoCodec::H264,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Auto => "Auto",
            Self::H264 => codec_label(VideoCodec::H264),
            Self::Hevc => codec_label(VideoCodec::Hevc),
        }
    }
}

pub fn codec_label(codec: VideoCodec) -> &'static str {
    match codec {
        VideoCodec::H264 => "H.264",
        VideoCodec::Hevc => "HEVC",
        VideoCodec::Av1 => "AV1",
    }
}

pub fn quality_label(quality: StreamQuality) -> &'static str {
    match quality {
        StreamQuality::Balanced => "Balanced",
        StreamQuality::Sharp => "Sharp",
        StreamQuality::Native => "Native",
    }
}

/// How the user wants video and sound to travel from a host.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MediaTransportPref {
    /// QUIC where it works.
    #[default]
    Auto,
    /// The same, but the user hears of it where it doesn't.
    Quic,
    Tcp,
}

impl MediaTransportPref {
    pub fn label(self) -> &'static str {
        match self {
            Self::Auto => "Auto",
            Self::Quic => transport_label(MediaTransport::Quic),
            Self::Tcp => transport_label(MediaTransport::Tcp),
        }
    }
}

pub fn transport_label(transport: MediaTransport) -> &'static str {
    match transport {
        MediaTransport::Quic => "QUIC",
        MediaTransport::Tcp => "TCP",
    }
}

/// What the user last chose in sessions with one host.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct HostSessionPrefs {
    /// `None` for the host's primary display.
    pub display_id: Option<String>,
    pub follow_mode: FollowMode,
    pub clipboard_enabled: bool,
    pub capture_hotkeys: bool,
    pub auto_game_mode: bool,
    /// Silences the host's sound on this device.
    pub audio_muted: bool,
    /// Silences the host's own speakers.
    pub host_audio_muted: bool,
    /// Whether the session's window was fullscreen.
    #[serde(default)]
    pub fullscreen: bool,
    /// Shows the host's own cursor in the picture instead of this device's.
    #[serde(default)]
    pub show_host_cursor: bool,
    /// Sends Ctrl as Cmd or Win, and the other way round.
    #[serde(default)]
    pub swap_ctrl_cmd: bool,
    #[serde(default)]
    pub video_codec: VideoCodecPref,
    #[serde(default)]
    pub media_transport: MediaTransportPref,
    #[serde(default)]
    pub stream_quality: StreamQuality,
    /// Keeps this device's displays on while connected.
    #[serde(default = "default_true")]
    pub keep_client_awake: bool,
    /// Asks the host to keep its displays on while connected.
    #[serde(default = "default_true")]
    pub keep_host_awake: bool,
    /// Shows the statistics of the stream in a corner of the picture.
    #[serde(default)]
    pub show_stats: bool,
    /// One of [`TARGET_FPS`](iris_proto::protocol::TARGET_FPS).
    #[serde(default = "default_target_fps")]
    pub target_fps: u32,
    /// In megabits a second, one of [`BITRATE_LIMITS`](iris_proto::protocol::BITRATE_LIMITS).
    #[serde(default)]
    pub bitrate_limit: u32,
    /// Has the host's displays take the resolution closest to this window while connected.
    #[serde(default)]
    pub match_resolution: bool,
}

fn default_target_fps() -> u32 {
    DEFAULT_TARGET_FPS
}

impl Default for HostSessionPrefs {
    fn default() -> Self {
        Self {
            display_id: None,
            follow_mode: FollowMode::Off,
            clipboard_enabled: true,
            capture_hotkeys: false,
            auto_game_mode: true,
            audio_muted: false,
            host_audio_muted: false,
            fullscreen: false,
            show_host_cursor: false,
            swap_ctrl_cmd: false,
            video_codec: VideoCodecPref::Auto,
            media_transport: MediaTransportPref::Auto,
            stream_quality: StreamQuality::Balanced,
            keep_client_awake: true,
            keep_host_awake: true,
            show_stats: false,
            target_fps: DEFAULT_TARGET_FPS,
            bitrate_limit: AUTO_BITRATE,
            match_resolution: false,
        }
    }
}

/// A host this device has been accepted by.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SavedDevice {
    pub name: String,
    /// `None` until discovery or the host's capabilities tell.
    pub os: Option<HostOs>,
    /// Normalized `host:port`. Identifies the entry.
    pub address: String,
    /// Where else this host has answered, such as on the tailnet.
    //
    // shortcut: every new address stays, forget old ones when hosts that change theirs often make
    // connecting slow.
    #[serde(default)]
    pub alternate_addresses: Vec<String>,
    /// What wakes the host over Wake-on-LAN, as `AA:BB:CC:DD:EE:FF`.
    #[serde(default)]
    pub mac_addresses: Vec<String>,
    /// SHA-256 of the TLS certificate trusted on first use.
    pub cert_sha256: [u8; 32],
    #[serde(default)]
    pub prefs: HostSessionPrefs,
    /// Whether the user chose `name`; otherwise it follows the host's own.
    #[serde(default)]
    pub custom_name: bool,
}

impl SavedDevice {
    pub fn has_address(&self, address: &str) -> bool {
        self.addresses().any(|known| known == address)
    }

    pub fn addresses(&self) -> impl Iterator<Item = &String> {
        std::iter::once(&self.address).chain(&self.alternate_addresses)
    }

    /// Whether `found` seems to be this host. Names prove nothing, so whoever connects there has to
    /// check the certificate.
    pub fn matches(&self, found: &DiscoveredHostInfo) -> bool {
        self.has_address(&found.address) || self.is_called(&found.name)
    }

    fn is_called(&self, name: &str) -> bool {
        let name = base_name(name);
        let hosts = self.addresses().map(|address| host_of(address));
        hosts
            .filter(|host| host.parse::<IpAddr>().is_err())
            .chain([self.name.as_str()])
            .any(|known| base_name(known) == name)
    }

    /// Every address to try, best first: those that discovery sees now, then the rest, and the
    /// local network before others in both.
    pub fn candidates(&self, discovered: &[DiscoveredHostInfo]) -> Vec<String> {
        let found = discovered.iter().filter(|found| self.matches(found));
        let online: Vec<_> = found.map(|found| &found.address).collect();
        let mut candidates = Vec::new();
        for address in self.addresses().chain(online.iter().copied()) {
            if !candidates.contains(address) {
                candidates.push(address.clone());
            }
        }
        candidates.sort_by_key(|address| (!online.contains(&address), !is_local(address)));
        candidates
    }
}

/// The saved device that a typed address means, if any, and every address to try, best first.
/// `typed` is normalized, and `port_typed` tells whether its port is the user's choice.
pub fn resolve_typed<'a>(
    typed: &str,
    port_typed: bool,
    saved: &'a [SavedDevice],
    discovered: &[DiscoveredHostInfo],
) -> (Option<&'a SavedDevice>, Vec<String>) {
    let mut devices = saved.iter();
    let exact = devices
        .clone()
        .find(|device| device.address == typed)
        .or_else(|| devices.clone().find(|device| device.has_address(typed)));
    if let Some(device) = exact {
        return (Some(device), device.candidates(discovered));
    }
    let host = host_of(typed);
    let name = base_name(host);
    // Behind a router, another port of the same address can be another machine.
    if port_typed && name.contains(['.', ':']) {
        return (None, vec![typed.into()]);
    }
    let found = discovered
        .iter()
        .find(|found| base_name(&found.name) == name || host_of(&found.address) == host);
    let known = devices
        .clone()
        .find(|device| device.is_called(host))
        // The user may have renamed it.
        .or_else(|| {
            found.and_then(|found| devices.find(|device| device.has_address(&found.address)))
        });
    let resolved = match known {
        Some(device) => device.candidates(discovered),
        None => found
            .map(|found| found.address.clone())
            .into_iter()
            .collect(),
    };
    let mut candidates = Vec::new();
    for mut address in resolved {
        if let (true, Some((host, _)), Some((_, port))) =
            (port_typed, address.rsplit_once(':'), typed.rsplit_once(':'))
        {
            address = format!("{host}:{port}");
        }
        if !candidates.contains(&address) {
            candidates.push(address);
        }
    }
    // The system's DNS may know the name too.
    if !candidates.iter().any(|address| address == typed) {
        candidates.push(typed.into());
    }
    (known, candidates)
}

/// The host of a normalized `host:port`.
fn host_of(address: &str) -> &str {
    let host = address.rsplit_once(':').map_or(address, |(host, _)| host);
    host.trim_matches(['[', ']'])
}

/// A device's name without what the local network or Tailscale adds to it.
fn base_name(name: &str) -> String {
    let name = name.strip_suffix(TAILSCALE_SUFFIX).unwrap_or(name);
    let name = name.trim_end_matches('.').to_lowercase();
    if name.ends_with(".ts.net") {
        return name.split('.').next().unwrap_or_default().into();
    }
    name.strip_suffix(".local").unwrap_or(&name).into()
}

/// Whether the address is on the local network. Tailscale's are not.
fn is_local(address: &str) -> bool {
    let host = host_of(address);
    match host.parse() {
        Ok(IpAddr::V4(ip)) => ip.is_private() || ip.is_link_local() || ip.is_loopback(),
        Ok(IpAddr::V6(ip)) => {
            let tailscale = matches!(ip.segments(), [0xfd7a, 0x115c, 0xa1e0, ..]);
            ip.is_loopback() || ip.is_unicast_link_local() || ip.is_unique_local() && !tailscale
        }
        Err(_) => host.ends_with(".local"),
    }
}

/// The entry of the host with this certificate, preferably the one with this address.
fn position_of(devices: &[SavedDevice], address: &str, cert_sha256: &[u8; 32]) -> Option<usize> {
    let same = |device: &SavedDevice| device.cert_sha256 == *cert_sha256;
    devices
        .iter()
        .position(|device| same(device) && device.address == address)
        .or_else(|| devices.iter().position(same))
}

/// Adds `device`, or updates the entry of the same host and keeps what the user chose there. The
/// certificate tells hosts apart. One that is new replaces the one that its address had.
pub fn upsert_device(devices: &mut Vec<SavedDevice>, device: SavedDevice) {
    let known = position_of(devices, &device.address, &device.cert_sha256)
        .or_else(|| devices.iter().position(|d| d.address == device.address));
    match known.map(|index| &mut devices[index]) {
        Some(existing) => {
            for address in device.addresses() {
                if !existing.has_address(address) {
                    existing.alternate_addresses.push(address.clone());
                }
            }
            for mac in device.mac_addresses {
                if !existing.mac_addresses.contains(&mac) {
                    existing.mac_addresses.push(mac);
                }
            }
            existing.os = device.os.or(existing.os);
            existing.cert_sha256 = device.cert_sha256;
            if !existing.custom_name {
                existing.name = device.name;
            }
        }
        None => devices.push(device),
    }
}

fn find_device<'a>(
    devices: &'a mut [SavedDevice],
    address: &str,
) -> io::Result<&'a mut SavedDevice> {
    let mut devices = devices.iter_mut();
    devices
        .find(|device| device.address == address)
        .ok_or_else(|| io::Error::new(ErrorKind::NotFound, format!("{address} is not saved")))
}

/// Files in the OS configuration directory.
#[derive(Debug, Clone)]
pub struct Store {
    dir: PathBuf,
}

impl Store {
    pub fn open_default() -> io::Result<Self> {
        let base = dirs::config_dir()
            .ok_or_else(|| io::Error::new(ErrorKind::NotFound, "no configuration directory"))?;
        Ok(Self::at(base.join("Iris")))
    }

    pub fn at(dir: PathBuf) -> Self {
        Self { dir }
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    pub fn load_config(&self) -> io::Result<AppConfig> {
        self.load("config.json")
    }

    pub fn save_config(&self, config: &AppConfig) -> io::Result<()> {
        self.save("config.json", config)
    }

    /// Changes the file, so that views holding an older copy undo nothing.
    pub fn update_config(&self, change: impl FnOnce(&mut AppConfig)) -> io::Result<()> {
        let mut config = self.load_config()?;
        change(&mut config);
        self.save_config(&config)
    }

    pub fn load_devices(&self) -> io::Result<Vec<SavedDevice>> {
        self.load("saved_devices.json")
    }

    pub fn save_devices(&self, devices: &[SavedDevice]) -> io::Result<()> {
        self.save("saved_devices.json", devices)
    }

    /// Changes the list on disk, so that views holding an older copy undo nothing, and returns it.
    pub fn update_devices(
        &self,
        change: impl FnOnce(&mut Vec<SavedDevice>) -> io::Result<()>,
    ) -> io::Result<Vec<SavedDevice>> {
        let mut devices = self.load_devices()?;
        change(&mut devices)?;
        self.save_devices(&devices)?;
        Ok(devices)
    }

    /// `address` identifies a saved device. Returns the new list.
    pub fn rename_device(&self, address: &str, new_name: &str) -> io::Result<Vec<SavedDevice>> {
        let name = new_name.trim();
        if name.is_empty() {
            return Err(io::Error::new(
                ErrorKind::InvalidInput,
                "the name cannot be empty",
            ));
        }
        self.update_devices(|devices| {
            let device = find_device(devices, address)?;
            device.name = name.into();
            device.custom_name = true;
            Ok(())
        })
    }

    /// The address that identifies the saved device with this certificate, which can be another
    /// than the one it was reached at.
    pub fn saved_address(&self, address: &str, cert_sha256: &[u8; 32]) -> Option<String> {
        let mut devices = self.load_devices().ok()?;
        let index = position_of(&devices, address, cert_sha256)?;
        Some(devices.swap_remove(index).address)
    }

    /// The defaults for a host that is not saved.
    pub fn load_host_prefs(&self, address: &str) -> HostSessionPrefs {
        let devices = self.load_devices().unwrap_or_default();
        let device = devices.into_iter().find(|d| d.address == address);
        device.map(|device| device.prefs).unwrap_or_default()
    }

    /// As far as is known.
    pub fn host_os(&self, address: &str) -> Option<HostOs> {
        let devices = self.load_devices().ok()?;
        devices.into_iter().find(|d| d.address == address)?.os
    }

    /// Fails for a host that is not saved.
    pub fn save_host_prefs(&self, address: &str, prefs: &HostSessionPrefs) -> io::Result<()> {
        self.update_devices(|devices| {
            find_device(devices, address)?.prefs = prefs.clone();
            Ok(())
        })
        .map(drop)
    }

    /// Never replaces a damaged file: a new identity would lose every pairing.
    //
    // shortcut: the key is a file only this OS user can read, move it to the OS keychain when
    // other processes of the same user are in the threat model.
    pub fn load_or_create_identity(&self) -> io::Result<DeviceIdentity> {
        let path = self.dir.join("identity.key");
        match fs::read(&path) {
            Ok(bytes) => {
                let secret = bytes.as_slice().try_into().map_err(|_| {
                    io::Error::new(
                        ErrorKind::InvalidData,
                        format!("{} is damaged", path.display()),
                    )
                })?;
                Ok(DeviceIdentity::from_secret_bytes(secret))
            }
            Err(error) if error.kind() == ErrorKind::NotFound => {
                let identity = DeviceIdentity::generate();
                self.write(&path, &identity.secret_bytes())?;
                Ok(identity)
            }
            Err(error) => Err(error),
        }
    }

    /// A missing file gives the default. An unreadable one is set aside, so that the next save
    /// cannot destroy it, and reported.
    fn load<T: DeserializeOwned + Default>(&self, name: &str) -> io::Result<T> {
        let path = self.dir.join(name);
        let bytes = match fs::read(&path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(T::default()),
            Err(error) => return Err(error),
        };
        serde_json::from_slice(&bytes).map_err(|error| {
            let aside = path.with_extension("json.damaged");
            let kept = match fs::rename(&path, &aside) {
                Ok(()) => format!("kept as {}", aside.display()),
                Err(error) => format!("could not be set aside: {error}"),
            };
            io::Error::new(
                ErrorKind::InvalidData,
                format!("{name} is damaged ({error}); {kept}"),
            )
        })
    }

    fn save<T: Serialize + ?Sized>(&self, name: &str, value: &T) -> io::Result<()> {
        self.write(&self.dir.join(name), &serde_json::to_vec_pretty(value)?)
    }

    /// Writes beside the target and renames, so a crash leaves the old file.
    fn write(&self, path: &Path, bytes: &[u8]) -> io::Result<()> {
        fs::create_dir_all(&self.dir)?;
        let temp = path.with_extension("tmp");
        let mut options = fs::OpenOptions::new();
        options.write(true).create(true).truncate(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        let mut file = options.open(&temp)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        drop(file);
        fs::rename(temp, path)
    }
}

/// A menu that a button of the session toolbar opens.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ToolbarMenu {
    Host,
    Displays,
    View,
    Input,
    Audio,
    /// Asks whether to restart the host. Comes from `Host`.
    ConfirmRestart,
}

impl ToolbarMenu {
    /// The menu whose button leads to this one.
    pub fn opened_by(self) -> Self {
        match self {
            Self::ConfirmRestart => Self::Host,
            menu => menu,
        }
    }
}

/// What the session toolbar shows and which input mode it asks for.
#[derive(Debug, Clone)]
pub struct SessionHudState {
    pub collapsed: bool,
    pub open_menu: Option<ToolbarMenu>,
    pub files_open: bool,
    pub displays: Vec<DisplayInfo>,
    /// Set by `DisplayChanged`; until then the host streams its primary display.
    streamed_display: Option<String>,
    pub follow_mode: FollowMode,
    pub capture_hotkeys: bool,
    pub game_mode: bool,
    /// Sends no input to the host. Every session starts without it.
    pub view_only: bool,
    pub host_audio_muted: bool,
    pub show_host_cursor: bool,
    pub video_codec: VideoCodecPref,
    pub media_transport: MediaTransportPref,
    pub stream_quality: StreamQuality,
    pub keep_client_awake: bool,
    pub keep_host_awake: bool,
    /// Whether the host's own displays are black. Not kept for the next session, so that nobody
    /// blacks them out by accident.
    pub privacy_screen: bool,
    /// What carries the media now.
    pub active_transport: MediaTransport,
    /// Whether game mode follows `host_mouse_grabbed`.
    pub auto_game_mode: bool,
    /// Whether a game on the host has taken the mouse for itself.
    host_mouse_grabbed: bool,
    /// The user left game mode during this grab, so game mode waits for the next one or for a
    /// click on the screen. A reconnect keeps it, because the host then reports the same grab
    /// again.
    auto_grab_suppressed: bool,
    /// The grab that `auto_grab_suppressed` is about has ended.
    suppressed_grab_ended: bool,
    /// Features both peers support.
    pub capabilities: Capabilities,
    pub desktop_state: DesktopState,
    pub stats: Option<StreamStats>,
    pub rtt_ms: Option<f32>,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct StreamStats {
    pub fps: f32,
    pub bitrate_kbps: u32,
    /// What the host takes to encode a picture, on average.
    pub encode_ms: f32,
    pub codec: VideoCodec,
}

impl Default for SessionHudState {
    fn default() -> Self {
        Self {
            collapsed: false,
            open_menu: None,
            files_open: false,
            displays: Vec::new(),
            streamed_display: None,
            follow_mode: FollowMode::Off,
            capture_hotkeys: false,
            game_mode: false,
            view_only: false,
            host_audio_muted: false,
            show_host_cursor: false,
            video_codec: VideoCodecPref::Auto,
            media_transport: MediaTransportPref::Auto,
            stream_quality: StreamQuality::Balanced,
            keep_client_awake: true,
            keep_host_awake: true,
            privacy_screen: false,
            active_transport: MediaTransport::Tcp,
            auto_game_mode: true,
            host_mouse_grabbed: false,
            auto_grab_suppressed: false,
            suppressed_grab_ended: false,
            capabilities: Capabilities::default(),
            desktop_state: DesktopState::Unknown,
            stats: None,
            rtt_ms: None,
        }
    }
}

impl SessionHudState {
    pub fn apply(&mut self, event: &ClientEvent) {
        match event {
            ClientEvent::Connected(host) => {
                self.capabilities = host.capabilities;
                // The host tells only of changes from this.
                self.host_mouse_grabbed = false;
                self.active_transport = MediaTransport::Tcp;
            }
            ClientEvent::MediaTransport(transport) => self.active_transport = *transport,
            ClientEvent::MouseGrabChanged(grabbed) => {
                self.host_mouse_grabbed = *grabbed;
                self.suppressed_grab_ended |= !*grabbed;
            }
            ClientEvent::DisplayList(displays) => self.displays = displays.clone(),
            ClientEvent::DisplayChanged(display) => {
                self.streamed_display = Some(display.id.clone());
                match self.displays.iter_mut().find(|d| d.id == display.id) {
                    Some(known) => *known = display.clone(),
                    None => self.displays.push(display.clone()),
                }
            }
            ClientEvent::Pong { rtt_ms } => self.rtt_ms = Some(*rtt_ms),
            ClientEvent::StreamStats(stats) => self.stats = Some(*stats),
            ClientEvent::DesktopStateChanged(state) => self.desktop_state = *state,
            _ => {}
        }
    }

    pub fn streamed_display(&self) -> Option<&DisplayInfo> {
        match &self.streamed_display {
            Some(id) => self.displays.iter().find(|d| d.id == *id),
            None => self.displays.iter().find(|d| d.is_primary),
        }
    }

    /// What keeps the user's desktop out of reach, if the host says so.
    pub fn secure_desktop(&self) -> Option<&'static str> {
        match self.desktop_state {
            DesktopState::LockScreen => Some("Locked"),
            DesktopState::SecureUac => Some("UAC Prompt"),
            DesktopState::UserDesktop | DesktopState::Unknown => None,
        }
    }

    /// The pointer is locked in game mode, so nothing clickable stays open.
    pub fn enter_game_mode(&mut self) {
        self.game_mode = true;
        self.auto_grab_suppressed = false;
        self.open_menu = None;
        self.files_open = false;
    }

    /// Keeps game mode off for the rest of this grab.
    pub fn suppress_auto_game(&mut self) {
        self.auto_grab_suppressed = self.host_mouse_grabbed;
        self.suppressed_grab_ended = false;
    }

    /// The user wants game mode to follow the host again, also during this grab.
    pub fn resume_auto_game(&mut self) {
        self.auto_grab_suppressed = false;
    }

    /// Ends the suppression at a new grab, but only if it starts while the user is at the screen.
    pub fn resume_at_new_grab(&mut self, at_screen: bool) {
        if self.host_mouse_grabbed {
            self.auto_grab_suppressed &= !(at_screen && self.suppressed_grab_ended);
            self.suppressed_grab_ended = false;
        }
    }

    /// What the host's last mouse grab or release asks of game mode, if it has to change.
    pub fn auto_game_change(&self) -> Option<bool> {
        let wanted = self.host_mouse_grabbed && !self.auto_grab_suppressed && !self.view_only;
        (self.auto_game_mode && wanted != self.game_mode).then_some(wanted)
    }

    /// The escape chord ends game mode and keeps hotkey capture; pressed again, it ends that too.
    pub fn escape_capture(&mut self) {
        self.suppress_auto_game();
        if self.game_mode {
            self.game_mode = false;
        } else {
            self.capture_hotkeys = false;
        }
    }

    /// Gives all input back to this device.
    pub fn release_capture(&mut self) {
        self.capture_hotkeys = false;
        self.game_mode = false;
    }

    pub fn capture_mode(&self) -> CaptureMode {
        if self.view_only {
            CaptureMode::Disabled
        } else if self.game_mode {
            CaptureMode::GameMode
        } else if self.capture_hotkeys {
            CaptureMode::HotkeysOnly
        } else {
            CaptureMode::Disabled
        }
    }

    pub fn input_mode(&self) -> InputMode {
        if self.game_mode {
            InputMode::Game
        } else {
            InputMode::Desktop
        }
    }
}

pub fn follow_mode_label(mode: FollowMode) -> &'static str {
    match mode {
        FollowMode::Off => "Off",
        FollowMode::Cursor => "Cursor",
        FollowMode::ActiveWindow => "Window",
        FollowMode::Both => "Both",
    }
}

pub fn display_label(display: &DisplayInfo) -> String {
    let primary = if display.is_primary {
        " · Primary"
    } else {
        ""
    };
    let DisplayInfo {
        name,
        width,
        height,
        ..
    } = display;
    format!("{name} · {width}×{height}{primary}")
}

/// A client asking to pair, or already trusted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PeerInfo {
    pub name: String,
    pub public_key: [u8; 32],
}

impl PeerInfo {
    pub fn device_id(&self) -> DeviceId {
        DeviceId::from_public_key(&self.public_key)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum HostStatus {
    #[default]
    Stopped,
    Starting,
    Listening {
        port: u16,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HostEvent {
    Listening {
        port: u16,
    },
    Stopped,
    /// Sharing could not start.
    Failed(String),
    /// Something else went wrong; sharing goes on.
    Error(String),
    Viewers(usize),
    PairingRequested(PeerInfo),
    SessionStarted(ActiveSessionInfo),
    SessionEnded(u64),
    /// The client gave up before anyone answered.
    PairingCancelled {
        public_key: [u8; 32],
    },
    TrustedClients(Vec<PeerInfo>),
    /// `None` when the system would not say.
    Service(Option<ServiceState>),
    /// The service runs another version of this program.
    ServiceOutdated,
    /// Installing, updating or removing remote unlock is over.
    RemoteUnlockChanged(Result<(), String>),
}

#[derive(Debug, Clone, Default)]
pub struct HostPanelState {
    pub status: HostStatus,
    pub viewers: usize,
    pub pending: Vec<PeerInfo>,
    pub sessions: Vec<ActiveSessionInfo>,
    pub trusted: Vec<PeerInfo>,
    /// `None` until the system has told.
    pub service: Option<ServiceState>,
    /// The service runs another version of this program.
    pub service_outdated: bool,
    /// While remote unlock is being installed, updated or removed.
    pub changing_unlock: bool,
    pub error: Option<String>,
}

impl HostPanelState {
    pub fn starting(&mut self) {
        self.status = HostStatus::Starting;
        self.error = None;
    }

    pub fn apply(&mut self, event: HostEvent) {
        match event {
            HostEvent::Listening { port } => self.status = HostStatus::Listening { port },
            HostEvent::Stopped => self.stopped(),
            HostEvent::Failed(error) => {
                self.stopped();
                self.error = Some(error);
            }
            HostEvent::Error(error) => self.error = Some(error),
            HostEvent::Viewers(viewers) => self.viewers = viewers,
            HostEvent::PairingRequested(peer) => {
                self.take_pending(&peer.public_key);
                self.pending.push(peer);
            }
            HostEvent::SessionStarted(session) => self.sessions.push(session),
            HostEvent::SessionEnded(id) => self.sessions.retain(|s| s.session_id != id),
            HostEvent::PairingCancelled { public_key } => {
                self.take_pending(&public_key);
            }
            HostEvent::TrustedClients(trusted) => self.trusted = trusted,
            HostEvent::Service(service) => self.service = service,
            HostEvent::ServiceOutdated => self.service_outdated = true,
            HostEvent::RemoteUnlockChanged(result) => {
                self.changing_unlock = false;
                self.service_outdated &= result.is_err();
                self.error = result.err().map(|error| format!("Remote unlock: {error}"));
            }
        }
        // The service has the port, so this device is shared all the same. From `HostError::Bind`.
        let port_taken = |error: &mut String| error.contains("cannot listen on");
        if self.shared_by_service() {
            self.error.take_if(port_taken);
        }
    }

    /// The service for remote unlock is the host, instead of this app.
    pub fn shared_by_service(&self) -> bool {
        self.service == Some(ServiceState::Running)
    }

    pub fn take_pending(&mut self, public_key: &[u8; 32]) -> Option<PeerInfo> {
        let index = self
            .pending
            .iter()
            .position(|p| p.public_key == *public_key)?;
        Some(self.pending.remove(index))
    }

    fn stopped(&mut self) {
        self.status = HostStatus::Stopped;
        self.viewers = 0;
    }

    pub fn status_label(&self) -> String {
        if self.shared_by_service() {
            return "Sharing".into();
        }
        match self.status {
            HostStatus::Stopped => "Not sharing".into(),
            HostStatus::Starting => "Starting…".into(),
            HostStatus::Listening { .. } if self.viewers == 0 => "Sharing".into(),
            HostStatus::Listening { .. } if self.viewers == 1 => "Sharing with 1 viewer".into(),
            HostStatus::Listening { .. } => format!("Sharing with {} viewers", self.viewers),
        }
    }
}

/// Rectangle in window pixels.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Rect {
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
}

impl Rect {
    /// Largest centred rectangle with the picture's aspect ratio. `None` if either is empty.
    pub fn fit(self, picture_width: u32, picture_height: u32) -> Option<Self> {
        if picture_width == 0 || picture_height == 0 || self.width <= 0.0 || self.height <= 0.0 {
            return None;
        }
        let (picture_width, picture_height) = (picture_width as f32, picture_height as f32);
        let scale = (self.width / picture_width).min(self.height / picture_height);
        let (width, height) = (picture_width * scale, picture_height * scale);
        Some(Self {
            x: self.x + (self.width - width) / 2.0,
            y: self.y + (self.height - height) / 2.0,
            width,
            height,
        })
    }

    /// Maps a window position to 0.0–1.0 on each axis. Positions on the black bars give `None`,
    /// or the nearest edge with `clamp`, which keeps drags alive.
    pub fn normalize(self, x: f32, y: f32, clamp: bool) -> Option<(f32, f32)> {
        let position = ((x - self.x) / self.width, (y - self.y) / self.height);
        let inside = |v: f32| (0.0..=1.0).contains(&v);
        if clamp {
            Some((position.0.clamp(0.0, 1.0), position.1.clamp(0.0, 1.0)))
        } else {
            (inside(position.0) && inside(position.1)).then_some(position)
        }
    }
}

#[cfg(test)]
mod tests {
    use iris_proto::protocol::AUTO_FPS;

    use super::*;

    fn device(address: &str, os: Option<HostOs>) -> SavedDevice {
        SavedDevice {
            name: "Desk".into(),
            os,
            address: address.into(),
            alternate_addresses: Vec::new(),
            mac_addresses: Vec::new(),
            cert_sha256: [7; 32],
            prefs: HostSessionPrefs::default(),
            custom_name: false,
        }
    }

    fn display(id: &str, is_primary: bool) -> DisplayInfo {
        DisplayInfo {
            id: id.into(),
            name: id.into(),
            x: 0,
            y: 0,
            width: 1920,
            height: 1080,
            scale_factor: 1.0,
            is_primary,
        }
    }

    #[test]
    fn settings_survive_a_restart() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::at(dir.path().join("new"));
        assert_eq!(store.load_config().unwrap(), AppConfig::default());
        assert!(store.load_devices().unwrap().is_empty());

        let config = AppConfig {
            host_port: 9000,
            auto_share: true,
            allow_camera_monitor: true,
            close_to_tray: false,
            start_on_login: true,
            start_minimized: true,
            check_for_updates: false,
        };
        let devices = vec![device("a:1", Some(HostOs::MacOs)), device("b:2", None)];
        store.save_config(&config).unwrap();
        store.save_devices(&devices).unwrap();
        let id = store.load_or_create_identity().unwrap().device_id();

        assert_eq!(store.load_config().unwrap(), config);
        assert_eq!(store.load_devices().unwrap(), devices);
        assert_eq!(store.load_or_create_identity().unwrap().device_id(), id);
    }

    #[test]
    fn settings_that_older_versions_lack_get_their_defaults() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("config.json"), r#"{"host_port":8000}"#).unwrap();
        let old = AppConfig {
            host_port: 8000,
            auto_share: false,
            allow_camera_monitor: false,
            close_to_tray: true,
            start_on_login: false,
            start_minimized: false,
            check_for_updates: true,
        };
        assert_eq!(Store::at(dir.path().into()).load_config().unwrap(), old);
    }

    #[test]
    fn damaged_files_are_kept() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::at(dir.path().into());
        fs::write(dir.path().join("saved_devices.json"), "[{").unwrap();
        fs::write(dir.path().join("identity.key"), "short").unwrap();

        assert!(store.load_devices().is_err());
        store.save_devices(&[]).unwrap();
        let aside = dir.path().join("saved_devices.json.damaged");
        assert_eq!(fs::read(aside).unwrap(), b"[{");

        assert!(store.load_or_create_identity().is_err());
        assert_eq!(fs::read(dir.path().join("identity.key")).unwrap(), b"short");
    }

    #[test]
    fn reconnecting_updates_the_entry_and_keeps_a_known_os() {
        let mut devices = vec![device("a:1", Some(HostOs::MacOs))];
        let renamed = SavedDevice {
            name: "Renamed".into(),
            ..device("a:1", None)
        };
        upsert_device(&mut devices, renamed);
        let other = SavedDevice {
            cert_sha256: [8; 32],
            ..device("b:2", None)
        };
        upsert_device(&mut devices, other);
        assert_eq!(devices.len(), 2);
        assert_eq!(devices[0].name, "Renamed");
        assert_eq!(devices[0].os, Some(HostOs::MacOs));
    }

    #[test]
    fn a_host_is_saved_once_with_all_its_addresses() {
        let (lan, tailnet) = ("192.168.1.50:7890", "100.64.0.2:7890");
        let mut devices = vec![device(lan, None)];
        for address in [tailnet, lan, tailnet] {
            upsert_device(&mut devices, device(address, None));
        }
        assert_eq!(devices.len(), 1);
        assert_eq!(devices[0].address, lan);
        assert_eq!(devices[0].alternate_addresses, [tailnet]);

        let dir = tempfile::tempdir().unwrap();
        let store = Store::at(dir.path().into());
        store.save_devices(&devices).unwrap();
        assert_eq!(store.load_devices().unwrap(), devices);
        let saved = store.saved_address(tailnet, &[7; 32]);
        assert_eq!(saved.as_deref(), Some(lan));
        assert_eq!(store.saved_address(lan, &[8; 32]), None);

        // Another host that has the address on another network.
        let stranger = SavedDevice {
            cert_sha256: [8; 32],
            ..device(tailnet, None)
        };
        upsert_device(&mut devices, stranger);
        assert_eq!(devices.len(), 2);
        assert_eq!(devices[0].cert_sha256, [7; 32]);
    }

    #[test]
    fn a_host_keeps_every_mac_address_it_has_told() {
        let (ethernet, wifi) = ("AA:BB:CC:DD:EE:FF", "02:00:00:00:00:01");
        let mut devices = Vec::new();
        for macs in [vec![ethernet], vec![], vec![wifi, ethernet]] {
            let told = SavedDevice {
                mac_addresses: macs.into_iter().map(String::from).collect(),
                ..device("a:1", None)
            };
            upsert_device(&mut devices, told);
        }
        assert_eq!(devices[0].mac_addresses, [ethernet, wifi]);

        // As versions without Wake-on-LAN saved it.
        let mut saved = serde_json::to_value(&devices[0]).unwrap();
        saved.as_object_mut().unwrap().remove("mac_addresses");
        let old: SavedDevice = serde_json::from_value(saved).unwrap();
        assert!(old.mac_addresses.is_empty());
    }

    #[test]
    fn addresses_are_tried_best_first() {
        let (lan, tailnet) = ("192.168.1.50:7890", "100.64.0.2:7890");
        let found = |name: &str, address: &str| DiscoveredHostInfo {
            name: name.into(),
            os: None,
            address: address.into(),
        };
        let mut desk = device("8.8.8.8:7890", None);
        desk.alternate_addresses = [tailnet, lan, "[fd7a:115c:a1e0::2]:7890", "[fd00::2]:7890"]
            .map(String::from)
            .into();
        assert_eq!(
            desk.candidates(&[]),
            [
                lan,
                "[fd00::2]:7890",
                "8.8.8.8:7890",
                tailnet,
                "[fd7a:115c:a1e0::2]:7890"
            ]
        );

        let desk = device(lan, None);
        let (at_home, away) = (found("Desk", lan), found("desk (Tailscale)", tailnet));
        let other = found("Desk 2", "192.168.1.51:7890");
        assert_eq!(desk.candidates(&[away.clone(), other]), [tailnet, lan]);
        assert_eq!(desk.candidates(&[away, at_home]), [lan, tailnet]);
    }

    #[test]
    fn discovered_hosts_are_recognized_by_name() {
        let matches = |saved: &SavedDevice, name: &str| {
            saved.matches(&DiscoveredHostInfo {
                name: name.into(),
                os: None,
                address: "100.64.0.2:7890".into(),
            })
        };
        let desk = device("192.168.1.50:7890", None);
        for name in [
            "DESK",
            "desk.local",
            "Desk.tail1234.ts.net.",
            "desk (Tailscale)",
        ] {
            assert!(matches(&desk, name), "{name}");
        }
        for name in ["desk2", "192", ""] {
            assert!(!matches(&desk, name), "{name}");
        }
        // The user named it, but its address tells.
        let mut renamed = device("desk.local:7890", None);
        renamed.name = "Studio".into();
        assert!(matches(&renamed, "Desk"));
    }

    #[test]
    fn devices_from_before_newer_fields_load() {
        let dir = tempfile::tempdir().unwrap();
        let cert = serde_json::to_string(&[7; 32]).unwrap();
        let old =
            format!(r#"[{{"name":"Desk","os":"macos","address":"a:1","cert_sha256":{cert}}}]"#);
        fs::write(dir.path().join("saved_devices.json"), old).unwrap();
        let devices = Store::at(dir.path().into()).load_devices().unwrap();
        assert_eq!(devices, [device("a:1", Some(HostOs::MacOs))]);
    }

    #[test]
    fn prefs_from_before_newer_choices_load() {
        let old = r#"{"audio_muted":true}"#;
        let expected = HostSessionPrefs {
            audio_muted: true,
            ..Default::default()
        };
        assert_eq!(
            serde_json::from_str::<HostSessionPrefs>(old).unwrap(),
            expected
        );
        assert!(!expected.fullscreen && !expected.show_host_cursor && !expected.swap_ctrl_cmd);
        assert_eq!(expected.video_codec, VideoCodecPref::Auto);
        assert_eq!(expected.media_transport, MediaTransportPref::Auto);
        assert_eq!(expected.stream_quality, StreamQuality::Balanced);
        assert!(expected.keep_client_awake && expected.keep_host_awake);
        assert!(!expected.show_stats);
        assert_eq!(expected.target_fps, AUTO_FPS);
        assert_eq!(expected.bitrate_limit, AUTO_BITRATE);
        assert!(!expected.match_resolution);
    }

    #[test]
    fn saved_transports_keep_their_names() {
        for (pref, name) in [
            (MediaTransportPref::Auto, "auto"),
            (MediaTransportPref::Quic, "quic"),
            (MediaTransportPref::Tcp, "tcp"),
        ] {
            let saved = serde_json::json!({ "media_transport": name });
            let prefs: HostSessionPrefs = serde_json::from_value(saved).unwrap();
            assert_eq!(prefs.media_transport, pref);
            let saved = serde_json::to_value(&prefs).unwrap();
            assert_eq!(saved["media_transport"], name);
        }
    }

    #[test]
    fn hevc_is_asked_for_only_where_both_peers_have_it() {
        use VideoCodecPref::{Auto, Hevc, H264};
        for (pref, with_hevc) in [
            (Auto, VideoCodec::Hevc),
            (Hevc, VideoCodec::Hevc),
            (H264, VideoCodec::H264),
        ] {
            assert_eq!(pref.resolve(Capabilities::HEVC), with_hevc);
            let without = Capabilities(!Capabilities::HEVC.0);
            assert_eq!(pref.resolve(without), VideoCodec::H264);
        }
    }

    #[test]
    fn prefs_are_kept_for_each_host() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::at(dir.path().into());
        let devices = [device("a:1", None), device("b:2", None)];
        store.save_devices(&devices).unwrap();
        let prefs = HostSessionPrefs {
            display_id: Some("left".into()),
            follow_mode: FollowMode::Both,
            clipboard_enabled: false,
            capture_hotkeys: true,
            auto_game_mode: false,
            audio_muted: true,
            host_audio_muted: true,
            fullscreen: true,
            show_host_cursor: true,
            swap_ctrl_cmd: true,
            video_codec: VideoCodecPref::Hevc,
            media_transport: MediaTransportPref::Tcp,
            stream_quality: StreamQuality::Native,
            keep_client_awake: false,
            keep_host_awake: false,
            show_stats: true,
            target_fps: 120,
            bitrate_limit: 50,
            match_resolution: true,
        };
        store.save_host_prefs("a:1", &prefs).unwrap();
        assert_eq!(store.load_host_prefs("a:1"), prefs);
        assert_eq!(store.load_host_prefs("b:2"), HostSessionPrefs::default());

        let unsaved = store.save_host_prefs("c:3", &prefs).unwrap_err();
        assert_eq!(unsaved.kind(), ErrorKind::NotFound);
        assert_eq!(store.load_host_prefs("c:3"), HostSessionPrefs::default());
    }

    #[test]
    fn renaming_needs_a_name_and_a_saved_device() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::at(dir.path().into());
        store.save_devices(&[device("a:1", None)]).unwrap();
        for (address, name, error) in [
            ("a:1", "  ", ErrorKind::InvalidInput),
            ("b:2", "Studio", ErrorKind::NotFound),
        ] {
            assert_eq!(
                store.rename_device(address, name).unwrap_err().kind(),
                error
            );
        }
        assert_eq!(store.load_devices().unwrap(), [device("a:1", None)]);

        store.rename_device("a:1", " Studio ").unwrap();
        let devices = store.load_devices().unwrap();
        assert_eq!(devices[0].name, "Studio");
        assert!(devices[0].custom_name);
    }

    #[test]
    fn hud_tracks_the_streamed_display() {
        let mut hud = SessionHudState::default();
        hud.apply(&ClientEvent::DisplayList(vec![
            display("left", false),
            display("main", true),
        ]));
        assert_eq!(hud.streamed_display().unwrap().id, "main");
        hud.apply(&ClientEvent::DisplayChanged(display("left", false)));
        assert_eq!(hud.streamed_display().unwrap().id, "left");
        hud.apply(&ClientEvent::DisplayChanged(display("new", false)));
        assert_eq!(hud.displays.len(), 3);
        // Unplugged: the host has not said yet what it streams instead.
        hud.apply(&ClientEvent::DisplayList(vec![display("main", true)]));
        assert!(hud.streamed_display().is_none());
    }

    #[test]
    fn hud_marks_the_lock_screen_and_uac_prompts() {
        let mut hud = SessionHudState::default();
        assert_eq!(hud.secure_desktop(), None);
        for (state, mark) in [
            (DesktopState::UserDesktop, None),
            (DesktopState::LockScreen, Some("Locked")),
            (DesktopState::SecureUac, Some("UAC Prompt")),
            (DesktopState::UserDesktop, None),
        ] {
            hud.apply(&ClientEvent::DesktopStateChanged(state));
            assert_eq!(hud.secure_desktop(), mark);
        }
    }

    #[test]
    fn hud_capture_transitions() {
        let mut hud = SessionHudState {
            files_open: true,
            capture_hotkeys: true,
            ..Default::default()
        };
        assert_eq!(hud.capture_mode(), CaptureMode::HotkeysOnly);
        assert_eq!(hud.input_mode(), InputMode::Desktop);

        hud.enter_game_mode();
        assert_eq!(hud.capture_mode(), CaptureMode::GameMode);
        assert_eq!(hud.input_mode(), InputMode::Game);
        assert!(!hud.files_open);

        hud.release_capture();
        assert_eq!(hud.capture_mode(), CaptureMode::Disabled);
        assert_eq!(hud.input_mode(), InputMode::Desktop);
    }

    #[test]
    fn host_panel_follows_backend_events() {
        let peer = |key: u8| PeerInfo {
            name: format!("client {key}"),
            public_key: [key; 32],
        };
        let mut panel = HostPanelState::default();
        panel.starting();
        panel.apply(HostEvent::Listening { port: 7890 });
        assert_eq!(panel.status_label(), "Sharing");
        panel.apply(HostEvent::Viewers(2));
        assert_eq!(panel.status_label(), "Sharing with 2 viewers");

        // A client that retries is asked about once.
        for key in [1, 2, 1] {
            panel.apply(HostEvent::PairingRequested(peer(key)));
        }
        assert_eq!(panel.pending, [peer(2), peer(1)]);
        assert_eq!(panel.take_pending(&[2; 32]), Some(peer(2)));

        panel.apply(HostEvent::Failed("port in use".into()));
        assert_eq!(panel.status, HostStatus::Stopped);
        assert_eq!(panel.viewers, 0);
        // The service may still be asking.
        assert_eq!(panel.pending, [peer(1)]);
        assert_eq!(panel.error.as_deref(), Some("port in use"));
        panel.starting();
        assert!(panel.error.is_none());
    }

    #[test]
    fn a_running_service_counts_as_sharing() {
        let failed = |error: &str| HostEvent::Failed(format!("Could not share: {error}"));
        let port_taken = || failed("cannot listen on 0.0.0.0:7890: in use (os error 48)");
        let running = || HostEvent::Service(Some(ServiceState::Running));

        // Whichever comes first.
        for events in [[port_taken(), running()], [running(), port_taken()]] {
            let mut panel = HostPanelState::default();
            panel.starting();
            events.into_iter().for_each(|event| panel.apply(event));
            assert_eq!(panel.error, None);
            assert_eq!(panel.status_label(), "Sharing");
        }

        let mut panel = HostPanelState::default();
        panel.apply(failed("the identity is damaged"));
        panel.apply(running());
        assert!(panel.error.is_some());

        panel.apply(HostEvent::Service(Some(ServiceState::Stopped)));
        assert_eq!(panel.status_label(), "Not sharing");
        panel.apply(port_taken());
        assert!(panel.error.is_some());
    }

    #[test]
    fn letterboxed_positions_map_to_the_picture() {
        let area = |width, height| Rect {
            x: 100.0,
            y: 50.0,
            width,
            height,
        };
        // Bars above and below.
        let tall = area(1600.0, 1000.0).fit(1920, 1080).unwrap();
        assert_eq!((tall.width, tall.height, tall.y), (1600.0, 900.0, 100.0));
        assert_eq!(tall.normalize(900.0, 550.0, false), Some((0.5, 0.5)));
        assert_eq!(tall.normalize(100.0, 100.0, false), Some((0.0, 0.0)));
        assert_eq!(tall.normalize(900.0, 60.0, false), None);
        assert_eq!(tall.normalize(900.0, 60.0, true), Some((0.5, 0.0)));

        // Bars left and right.
        let wide = area(1000.0, 500.0).fit(500, 500).unwrap();
        assert_eq!((wide.x, wide.width), (350.0, 500.0));
        assert_eq!(wide.normalize(100.0, 300.0, false), None);

        assert_eq!(area(0.0, 10.0).fit(1, 1), None);
        assert_eq!(area(10.0, 10.0).fit(0, 1), None);
    }
}
