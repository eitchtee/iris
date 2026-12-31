//! Screen capture, input, clipboard, audio and encoding for Iris, vendored from
//! [voxl](https://github.com/tembo/voxl). See `UPSTREAM.md` for what differs.
//!
//! Iris code should build on [`live_capture`], [`live_audio`], [`live_input`], [`encoder_trait`],
//! [`displays`], [`follow`], [`mouse_grab`], [`cursor_shape`], [`clipboard`], [`gamepad`],
//! [`privacy_screen`], [`camera`], [`host_mic`] and [`protected_windows`]; the other modules are voxl's own.

// Upstream code that was private to voxl and never documented for callers.
#![allow(
    clippy::missing_safety_doc,
    clippy::new_without_default,
    clippy::not_unsafe_ptr_arg_deref
)]

pub mod access;
#[cfg(all(target_os = "linux", feature = "opus-audio"))]
pub mod audio;
pub mod camera;
#[cfg(target_os = "linux")]
pub mod capture;
pub mod clipboard;
#[cfg(any(target_os = "macos", feature = "x264"))]
pub mod convert;
#[cfg(target_os = "linux")]
pub mod corners;
pub mod cursor_shape;
#[cfg(target_os = "linux")]
pub mod desktop;
pub mod display_mode;
pub mod displays;
#[cfg(feature = "x264")]
pub mod encoder;
pub mod encoder_trait;
#[cfg(target_os = "linux")]
pub mod file_drop;
pub mod files;
pub mod follow;
pub mod gamepad;
pub mod help;
pub mod host_actions;
#[cfg(any(windows, target_os = "macos"))]
pub mod host_mic;
pub mod hub;
pub mod hw_encoder;
#[cfg(target_os = "linux")]
pub mod input;
pub mod keep_awake;
pub mod live_audio;
pub mod live_capture;
pub mod live_input;
#[cfg(any(windows, target_os = "macos"))]
pub mod live_mic;
mod local_input;
pub mod login;
#[cfg(target_os = "macos")]
pub mod mac;
pub mod mic;
pub mod mouse_grab;
pub mod mp4;
pub mod privacy_screen;
pub mod protected_windows;
pub mod record;
#[cfg(target_os = "linux")]
pub mod screen;
#[cfg(feature = "x264")]
mod serve;
pub mod server;
pub mod tls;
#[cfg(feature = "x264")]
pub mod video;
pub mod wait;
#[cfg(windows)]
pub mod win;
#[cfg(windows)]
pub mod win_desktop;
#[cfg(target_os = "linux")]
pub mod xdnd;

// The macOS and Windows backends provide the same modules with the same interfaces.
#[cfg(target_os = "macos")]
use mac::{capture, desktop, input, screen};
#[cfg(windows)]
use win::{capture, desktop, input, screen};

/// voxl's own server, driven by its command-line flags.
#[cfg(feature = "x264")]
pub use serve::run;

pub(crate) fn truthy(v: Option<&String>, default: bool) -> bool {
    v.map(|s| matches!(s.as_str(), "true" | "1" | "yes" | "on"))
        .unwrap_or(default)
}
