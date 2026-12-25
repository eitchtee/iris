use std::{io, net::SocketAddr, path::PathBuf};

#[derive(Debug, thiserror::Error)]
pub enum HostError {
    #[error("cannot access {}: {source}", path.display())]
    Storage { path: PathBuf, source: io::Error },
    /// Never repaired automatically: that would silently drop pairings or change the identity.
    #[error("{} is damaged: {reason}", path.display())]
    Corrupt { path: PathBuf, reason: String },
    #[error("TLS setup failed: {0}")]
    Tls(String),
    #[error("cannot listen on {addr}: {source}")]
    Bind { addr: SocketAddr, source: io::Error },
    #[error("LAN discovery failed: {0}")]
    Discovery(#[from] mdns_sd::Error),
}
