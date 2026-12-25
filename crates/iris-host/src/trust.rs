//! This host's identity and the clients it has been paired with.

use std::{
    io,
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

use base64::{prelude::BASE64_STANDARD, Engine};
use iris_proto::auth::{DeviceId, DeviceIdentity};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use tokio::sync::oneshot;

use crate::{storage, HostError};

/// Loads the host's long-term identity from `data_dir`, creating it on first use.
pub fn load_or_create_identity(data_dir: &Path) -> Result<DeviceIdentity, HostError> {
    let path = data_dir.join("identity.key");
    let secret = storage::read_or_create(&path, || {
        Ok(DeviceIdentity::generate().secret_bytes().to_vec())
    })?;
    let secret = <[u8; 32]>::try_from(secret).map_err(|bytes| HostError::Corrupt {
        reason: format!("{} bytes instead of 32", bytes.len()),
        path,
    })?;
    Ok(DeviceIdentity::from_secret_bytes(&secret))
}

/// An unknown client asking to pair. It has already proved that it holds `public_key`.
/// Dropping the prompt rejects the client.
#[derive(Debug)]
pub struct PairingPrompt {
    /// What the user should compare with the ID the client shows.
    pub device_id: String,
    /// Chosen by the client; proves nothing.
    pub device_name: String,
    pub public_key: [u8; 32],
    pub responder: oneshot::Sender<bool>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrustedClient {
    pub device_id: String,
    pub public_key_b64: String,
    pub label: String,
    pub added_at_unix: u64,
}

impl TrustedClient {
    pub fn public_key(&self) -> Option<[u8; 32]> {
        let key = BASE64_STANDARD.decode(&self.public_key_b64).ok()?;
        key.try_into().ok()
    }
}

/// The paired clients, kept in `trusted_clients.json`.
#[derive(Debug)]
pub struct TrustStore {
    path: PathBuf,
    clients: Mutex<Vec<TrustedClient>>,
}

impl TrustStore {
    pub fn load(data_dir: &Path) -> Result<Self, HostError> {
        let path = data_dir.join("trusted_clients.json");
        let clients: Vec<TrustedClient> = match std::fs::read(&path) {
            Ok(json) => serde_json::from_slice(&json).map_err(|e| HostError::Corrupt {
                path: path.clone(),
                reason: e.to_string(),
            })?,
            Err(e) if e.kind() == io::ErrorKind::NotFound => Vec::new(),
            Err(e) => return Err(storage::error(&path)(e)),
        };
        // An ID that isn't its key's would show the user one device and trust another.
        for c in &clients {
            let id = c
                .public_key()
                .map(|k| DeviceId::from_public_key(&k).to_string());
            if id.as_ref() != Some(&c.device_id) {
                return Err(HostError::Corrupt {
                    path,
                    reason: format!("the key of {} does not match its ID", c.device_id),
                });
            }
        }
        Ok(Self {
            path,
            clients: Mutex::new(clients),
        })
    }

    /// Takes the full key, because a device ID is too short to base trust on.
    pub fn is_trusted(&self, public_key: &[u8; 32]) -> bool {
        let key = BASE64_STANDARD.encode(public_key);
        self.clients.lock().iter().any(|c| c.public_key_b64 == key)
    }

    pub fn get_public_key(&self, device_id: &str) -> Option<[u8; 32]> {
        let clients = self.clients.lock();
        clients
            .iter()
            .find(|c| c.device_id == device_id)?
            .public_key()
    }

    /// Trusts a client from now on. A client that is already trusted gets the new label.
    pub fn add_trusted(&self, public_key: &[u8; 32], label: &str) -> Result<(), HostError> {
        let public_key_b64 = BASE64_STANDARD.encode(public_key);
        self.update(|clients| {
            clients.retain(|c| c.public_key_b64 != public_key_b64);
            clients.push(TrustedClient {
                device_id: DeviceId::from_public_key(public_key).to_string(),
                public_key_b64,
                label: label.into(),
                added_at_unix: SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .map_or(0, |d| d.as_secs()),
            });
        })
        .map(drop)
    }

    /// False if the client isn't paired.
    pub fn rename_trusted(
        &self,
        public_key: &[u8; 32],
        new_label: &str,
    ) -> Result<bool, HostError> {
        let key = BASE64_STANDARD.encode(public_key);
        let mut found = false;
        self.update(|clients| {
            if let Some(client) = clients.iter_mut().find(|c| c.public_key_b64 == key) {
                found = true;
                client.label = new_label.into();
            }
        })?;
        Ok(found)
    }

    /// Unpairs a client, which also ends its running sessions. False if it wasn't paired.
    pub fn remove_trusted(&self, device_id: &str) -> Result<bool, HostError> {
        self.update(|clients| clients.retain(|c| c.device_id != device_id))
    }

    pub fn list_trusted(&self) -> Vec<TrustedClient> {
        self.clients.lock().clone()
    }

    /// Applies `change` on disk first, so memory never trusts what a restart would not.
    /// Returns whether anything changed.
    fn update(&self, change: impl FnOnce(&mut Vec<TrustedClient>)) -> Result<bool, HostError> {
        let mut clients = self.clients.lock();
        let mut new = clients.clone();
        change(&mut new);
        if new == *clients {
            return Ok(false);
        }
        let json = serde_json::to_vec_pretty(&new)
            .map_err(|e| storage::error(&self.path)(io::Error::from(e)))?;
        storage::replace(&self.path, &json)?;
        *clients = new;
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identity_and_pairings_survive_a_restart() {
        let dir = tempfile::tempdir().unwrap();
        let id = load_or_create_identity(dir.path()).unwrap().device_id();
        assert_eq!(load_or_create_identity(dir.path()).unwrap().device_id(), id);

        let [a, b] = [(); 2].map(|_| DeviceIdentity::generate());
        let store = TrustStore::load(dir.path()).unwrap();
        store.add_trusted(&a.public_key(), "laptop").unwrap();
        store.add_trusted(&b.public_key(), "phone").unwrap();
        store.add_trusted(&a.public_key(), "new laptop").unwrap();
        assert!(store.remove_trusted(&b.device_id().to_string()).unwrap());
        assert!(!store.remove_trusted(&b.device_id().to_string()).unwrap());

        let store = TrustStore::load(dir.path()).unwrap();
        assert!(store.is_trusted(&a.public_key()));
        assert!(!store.is_trusted(&b.public_key()));
        let a_id = a.device_id().to_string();
        assert_eq!(store.get_public_key(&a_id), Some(a.public_key()));
        let labels: Vec<_> = store.list_trusted().into_iter().map(|c| c.label).collect();
        assert_eq!(labels, ["new laptop"]);
    }

    #[test]
    fn a_new_label_survives_a_restart() {
        let dir = tempfile::tempdir().unwrap();
        let [a, b, stranger] = [(); 3].map(|_| DeviceIdentity::generate().public_key());
        let store = TrustStore::load(dir.path()).unwrap();
        store.add_trusted(&a, "laptop").unwrap();
        store.add_trusted(&b, "phone").unwrap();
        let mut expected = store.list_trusted();
        expected[0].label = "work laptop".into();

        assert!(store.rename_trusted(&a, "work laptop").unwrap());
        assert!(store.rename_trusted(&a, "work laptop").unwrap());
        assert!(!store.rename_trusted(&stranger, "x").unwrap());

        let store = TrustStore::load(dir.path()).unwrap();
        assert_eq!(store.list_trusted(), expected);
    }

    #[test]
    fn damaged_files_are_reported_and_left_alone() {
        let dir = tempfile::tempdir().unwrap();
        let store = TrustStore::load(dir.path()).unwrap();
        store
            .add_trusted(&DeviceIdentity::generate().public_key(), "a")
            .unwrap();
        let path = dir.path().join("trusted_clients.json");
        let mut clients = store.list_trusted();
        clients[0].device_id = DeviceIdentity::generate().device_id().to_string();

        for bad in [b"{".to_vec(), serde_json::to_vec(&clients).unwrap()] {
            std::fs::write(&path, &bad).unwrap();
            let loaded = TrustStore::load(dir.path());
            assert!(matches!(loaded, Err(HostError::Corrupt { .. })));
            assert_eq!(std::fs::read(&path).unwrap(), bad);
        }

        std::fs::write(dir.path().join("identity.key"), b"short").unwrap();
        let identity = load_or_create_identity(dir.path());
        assert!(matches!(identity, Err(HostError::Corrupt { .. })));
    }
}
