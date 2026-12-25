//! Iris desktop app: connects to other devices and shares this one.
//!
//! The binary runs with the default [`Integrations`]. A build that has a decoder, a host backend,
//! discovery or file transfer passes them to [`run`].

mod app;
pub mod client;
pub mod integration;
mod keys;
pub mod state;
mod text_input;
mod ui;
pub mod views;

pub use app::run;
pub use integration::Integrations;
pub use state::Store;
