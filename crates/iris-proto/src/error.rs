use thiserror::Error;

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum ProtoError {
    #[error("frame truncated: need at least {needed} bytes, got {got}")]
    Truncated { needed: usize, got: usize },
    #[error("frame has {0} unexpected trailing bytes")]
    TrailingBytes(usize),
    #[error("unknown frame type {0:#04x}")]
    UnknownFrameType(u8),
    #[error("reserved video flag bits set: {0:#04x}")]
    InvalidFlags(u8),
    #[error("invalid key state {0:#04x}")]
    InvalidKeyState(u8),
    #[error("invalid Ed25519 public key")]
    InvalidPublicKey,
    #[error("challenge signature verification failed")]
    InvalidSignature,
}
