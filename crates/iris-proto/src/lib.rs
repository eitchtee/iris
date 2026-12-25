//! Wire protocol and domain types shared by the Iris host and clients.
//!
//! The specification lives in `docs/PROTOCOL.md`.

pub mod auth;
mod error;
pub mod frame;
pub mod hid;
pub mod protocol;

pub use error::ProtoError;
