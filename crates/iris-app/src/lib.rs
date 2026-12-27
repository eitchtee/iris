//! Iris desktop app: connects to other devices and shares this one.
//!
//! The UI reaches decoding, hosting, discovery and file transfer through [`Integrations`]; the
//! real ones are in [`backends`].

mod app;
mod audio;
pub mod autostart;
pub mod backends;
mod capture_bridge;
pub mod client;
pub mod clipboard;
pub mod gamepad;
mod host_windows;
mod icons;
pub mod integration;
mod keys;
mod mic;
mod native_cursor;
mod quic;
mod recorder;
pub mod state;
mod text_input;
pub mod toolbar_prefs;
mod tray;
mod ui;
pub mod updater;
pub mod video_surface;
pub mod views;
mod wol;

pub use app::run;
pub use integration::Integrations;
pub use state::Store;
