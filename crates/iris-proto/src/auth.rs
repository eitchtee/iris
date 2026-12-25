//! Device identity, challenge signatures and content hashing.

use std::fmt;

use ed25519_dalek::{Signature, Signer, SigningKey, VerifyingKey};
use sha2::{Digest, Sha256};

use crate::ProtoError;

/// Domain separator, so a challenge signature is never valid in another context.
const CHALLENGE_CONTEXT: &[u8] = b"iris-auth-v1";

const BASE32: &[u8; 32] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZ234567";

/// Long-term Ed25519 identity of a host or client.
#[derive(Debug, Clone)]
pub struct DeviceIdentity(SigningKey);

impl DeviceIdentity {
    pub fn generate() -> Self {
        Self::from_secret_bytes(&rand::random())
    }

    pub fn from_secret_bytes(secret: &[u8; 32]) -> Self {
        Self(SigningKey::from_bytes(secret))
    }

    /// Secret seed, for persisting the identity in secure storage.
    pub fn secret_bytes(&self) -> [u8; 32] {
        self.0.to_bytes()
    }

    pub fn public_key(&self) -> [u8; 32] {
        self.0.verifying_key().to_bytes()
    }

    pub fn device_id(&self) -> DeviceId {
        DeviceId::from_public_key(&self.public_key())
    }

    /// Signs a host's nonce. Binding the host key stops one host from relaying
    /// another host's challenge to us.
    pub fn sign_challenge(&self, host_public_key: &[u8; 32], nonce: &[u8; 32]) -> [u8; 64] {
        self.0
            .sign(&challenge_message(host_public_key, nonce))
            .to_bytes()
    }
}

pub fn verify_challenge(
    client_public_key: &[u8; 32],
    host_public_key: &[u8; 32],
    nonce: &[u8; 32],
    signature: &[u8; 64],
) -> Result<(), ProtoError> {
    VerifyingKey::from_bytes(client_public_key)
        .map_err(|_| ProtoError::InvalidPublicKey)?
        .verify_strict(
            &challenge_message(host_public_key, nonce),
            &Signature::from_bytes(signature),
        )
        .map_err(|_| ProtoError::InvalidSignature)
}

fn challenge_message(host_public_key: &[u8; 32], nonce: &[u8; 32]) -> Vec<u8> {
    [CHALLENGE_CONTEXT, host_public_key, nonce].concat()
}

/// Fingerprint for people to compare: the first 80 bits of the public key's
/// SHA-256, in base32. Trust decisions must use the full public key.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct DeviceId([u8; 10]);

impl DeviceId {
    pub fn from_public_key(public_key: &[u8; 32]) -> Self {
        let hash = content_sha256(public_key);
        Self(std::array::from_fn(|i| hash[i]))
    }
}

impl fmt::Display for DeviceId {
    /// Formats as `XXXX-XXXX-XXXX-XXXX`.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let bits = self.0.iter().fold(0u128, |n, b| n << 8 | u128::from(*b));
        for i in 0..16 {
            if i > 0 && i % 4 == 0 {
                f.write_str("-")?;
            }
            let digit = (bits >> (75 - 5 * i)) & 31;
            write!(f, "{}", char::from(BASE32[digit as usize]))?;
        }
        Ok(())
    }
}

/// Hash identifying clipboard content, so an update is not echoed to its sender.
pub fn content_sha256(content: &[u8]) -> [u8; 32] {
    Sha256::digest(content).into()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn signature_is_bound_to_client_host_and_nonce() {
        let client = DeviceIdentity::generate();
        let host = DeviceIdentity::generate().public_key();
        let other = DeviceIdentity::generate().public_key();
        let nonce = [7; 32];
        let signature = client.sign_challenge(&host, &nonce);
        let key = client.public_key();

        assert_eq!(verify_challenge(&key, &host, &nonce, &signature), Ok(()));

        let mut tampered = signature;
        tampered[0] ^= 1;
        for result in [
            verify_challenge(&other, &host, &nonce, &signature),
            verify_challenge(&key, &other, &nonce, &signature),
            verify_challenge(&key, &host, &[8; 32], &signature),
            verify_challenge(&key, &host, &nonce, &tampered),
        ] {
            assert_eq!(result, Err(ProtoError::InvalidSignature));
        }
    }

    #[test]
    fn identity_survives_persistence() {
        let identity = DeviceIdentity::generate();
        let restored = DeviceIdentity::from_secret_bytes(&identity.secret_bytes());
        assert_eq!(restored.public_key(), identity.public_key());
    }

    #[test]
    fn debug_output_hides_the_secret() {
        let identity = DeviceIdentity::from_secret_bytes(&[0xA7; 32]);
        let debug = format!("{identity:?}").to_lowercase();
        assert!(!debug.contains("167, 167") && !debug.contains("a7a7"));
    }

    #[test]
    fn content_hash_matches_sha256_vector() {
        // FIPS 180-2, "abc"
        assert_eq!(
            content_sha256(b"abc")[..8],
            [0xba, 0x78, 0x16, 0xbf, 0x8f, 0x01, 0xcf, 0xea]
        );
    }

    #[test]
    fn device_id_is_rfc4648_base32() {
        // RFC 4648 vector "foobar" -> MZXW6YTBOI, padded with zero bytes.
        assert_eq!(
            DeviceId(*b"foobar\0\0\0\0").to_string(),
            "MZXW-6YTB-OIAA-AAAA"
        );
    }
}
