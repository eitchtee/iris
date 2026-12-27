//! The machine being controlled: pairing, LAN discovery, and the encrypted server that
//! streams the screen, takes input and transfers files.
//!
//! What the server does to the machine itself goes through [`HostBackend`].

pub mod backend;
pub mod cli;
pub mod control_ipc;
pub mod discovery;
mod error;
mod files;
mod mac;
mod monitor;
mod quic;
pub mod self_install;
pub mod server;
mod session;
mod storage;
pub mod tailscale;
pub mod tls;
pub mod trust;
#[cfg(windows)]
pub mod win_service;

pub use backend::{
    CapturedFrame, CapturedPlane, FrameSource, HostBackend, LiveHostBackend, Microphone,
    StubBackend,
};
pub use error::HostError;
pub use files::FileAccess;
pub use iris_voxl::display_mode::recover_stale_modes;
pub use iris_voxl::keep_awake::KeepAwakeGuard;
#[cfg(any(windows, target_os = "macos"))]
pub use iris_voxl::live_mic::has_virtual_device;
pub use iris_voxl::privacy_screen::{privacy_screen_available, PrivacyScreenGuard};
/// For what the host's user decides in, see there.
pub use iris_voxl::protected_windows;
pub use server::{
    ActiveSessionInfo, HostConfig, HostHandle, HostServer, HostSessionEvent, HostStatus,
    SessionPermissions,
};
pub use storage::default_data_dir;
pub use trust::{BlockedClient, PairingPrompt, TrustStore, TrustedClient};

/// A name chosen by a peer, made safe to show and to log.
pub(crate) fn clean_name(name: &str) -> String {
    let name: String = name.chars().filter(|c| !c.is_control()).take(60).collect();
    match name.trim() {
        "" => "Unnamed device".into(),
        name => name.into(),
    }
}
