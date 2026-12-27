//! The seam between the UI and video decoding, hosting, LAN discovery and file transfer, which
//! [`backends`](crate::backends) implements. Everything left out of [`Integrations`] shows as
//! unavailable in the UI.

use std::sync::Arc;

use iris_host::{BlockedClient, FileAccess, SessionPermissions};
use iris_proto::frame::BinaryFrame;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender};

use crate::state::{HostEvent, HostOs};
use crate::video_surface::VideoFrameSurface;
use crate::views::files_drawer::{FileTransferEvent, FileTransferRequest};

pub struct DecodedFrame {
    pub width: u32,
    pub height: u32,
    /// Copied from the encoded frame, so that pointer positions name the picture they were made on.
    pub display_gen: u32,
    /// `width * height * 4` bytes, without row padding.
    pub bgra: Vec<u8>,
}

/// A picture that is ready to paint.
#[derive(Clone)]
pub struct VideoPicture {
    /// As in [`DecodedFrame`].
    pub display_gen: u32,
    pub surface: VideoFrameSurface,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VideoError {
    /// Decoding resumes once the host sends a keyframe.
    NeedsKeyframe,
    /// Worth telling the user.
    Failed(String),
}

/// Decodes one session's video. It lives on a thread of its own and may block.
pub trait FrameReceiver {
    /// Takes every [`BinaryFrame::Video`] in order. Returns the newest picture that is ready.
    fn receive(&mut self, frame: BinaryFrame) -> Result<Option<DecodedFrame>, VideoError>;

    /// As [`receive`](Self::receive), for painting. Leaves the picture on the GPU if it can.
    fn receive_surface(&mut self, frame: BinaryFrame) -> Result<Option<VideoPicture>, VideoError> {
        let Some(picture) = self.receive(frame)? else {
            return Ok(None);
        };
        let surface = VideoFrameSurface::from_bgra(picture.width, picture.height, picture.bgra)
            .map_err(VideoError::Failed)?;
        Ok(Some(VideoPicture {
            display_gen: picture.display_gen,
            surface,
        }))
    }
}

/// Runs on the decoding thread, so the decoder itself need not be `Send`.
pub type DecoderFactory = Arc<dyn Fn() -> Result<Box<dyn FrameReceiver>, String> + Send + Sync>;

/// Sharing this device. The UI thread calls these, so they must return at once and report
/// through events.
pub trait HostBackendBridge {
    /// What viewers can browse, download and upload.
    fn file_access(&self) -> &FileAccess;
    /// Called once at startup. Expected right away: `TrustedClients`. On Windows
    /// and macOS, `Service` follows, and again whenever it changes. `ServiceOutdated` comes at most
    /// once, after the service was found.
    ///
    /// Requests and sessions of a running service are reported and controlled like the app's own.
    fn subscribe(&self, events: UnboundedSender<HostEvent>);
    /// Answered by `Listening` or `Failed`. Requests that nobody has answered yet are cancelled.
    fn start(&self, port: u16);
    /// Answered by `Stopped`, after cancelling as `start` does.
    fn stop(&self);
    fn decide_pairing(&self, public_key: [u8; 32], accepted: bool);
    /// Answered by `TrustedClients`. Must also disconnect that client.
    fn revoke(&self, public_key: [u8; 32]);
    /// Called once, before `subscribe`. Expected after that: the complete list of blocked clients,
    /// and again whenever it changes.
    fn subscribe_blocked(&self, _blocked: UnboundedSender<Vec<BlockedClient>>) {}
    /// Refuses that client without asking, and does what `revoke` does. Answered by the list of
    /// blocked clients, and by `TrustedClients` if it was one.
    fn block(&self, _public_key: [u8; 32], _name: String) {}
    /// Lets that client ask again. Answered by the list of blocked clients.
    fn unblock(&self, _device_id: String) {}
    /// Answered by `TrustedClients`.
    fn rename(&self, _public_key: [u8; 32], _label: String) {}
    /// Takes effect at once.
    fn set_session_permissions(&self, _session_id: u64, _permissions: SessionPermissions) {}
    /// Whether clients may use the cameras and the microphone, from now on and in every later start.
    /// They may not until this is called. Taking it back ends their sessions.
    fn allow_camera_monitor(&self, _allowed: bool) {}
    /// Answered by `SessionEnded`.
    fn disconnect_session(&self, _session_id: u64) {}
    /// Installs, updates or removes the service for remote unlock, once an administrator has agreed.
    /// Installing first stops sharing, with `Stopped`, because the service needs the port.
    /// Answered by `RemoteUnlockChanged`.
    fn set_remote_unlock(&self, enabled: bool);
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoveredHostInfo {
    pub name: String,
    pub os: Option<HostOs>,
    /// `host:port`.
    pub address: String,
}

/// What file requests of one session need.
#[derive(Clone)]
pub struct FileSession {
    /// `host:port`.
    pub address: String,
    pub cert_sha256: [u8; 32],
    pub token: String,
}

/// Sends requests for one session; dropping it ends that session's transfers.
pub type FileRequests = Box<dyn Fn(FileTransferRequest)>;

pub trait FileTransferBridge {
    fn open(
        &self,
        session: FileSession,
        events: UnboundedSender<FileTransferEvent>,
    ) -> FileRequests;
}

#[derive(Default)]
pub struct Integrations {
    pub decoder: Option<DecoderFactory>,
    pub host: Option<Box<dyn HostBackendBridge>>,
    /// Each message is the complete list of hosts currently visible.
    pub discovery: Option<UnboundedReceiver<Vec<DiscoveredHostInfo>>>,
    pub files: Option<Box<dyn FileTransferBridge>>,
}
