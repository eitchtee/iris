//! The key that hosts know this device by.

use std::fs;
use std::io::{self, ErrorKind, Write};
use std::path::Path;

use iris_proto::auth::DeviceIdentity;

/// Never replaces a damaged file: a new identity would lose every pairing.
pub fn load_or_create(dir: &Path) -> io::Result<DeviceIdentity> {
    let path = dir.join("identity.key");
    match fs::read(&path) {
        Ok(bytes) => {
            let secret = bytes.as_slice().try_into().map_err(|_| {
                let message = format!("{} is damaged", path.display());
                io::Error::new(ErrorKind::InvalidData, message)
            })?;
            Ok(DeviceIdentity::from_secret_bytes(secret))
        }
        Err(error) if error.kind() == ErrorKind::NotFound => {
            let identity = DeviceIdentity::generate();
            write(&path, &identity.secret_bytes())?;
            Ok(identity)
        }
        Err(error) => Err(error),
    }
}

/// Writes beside the target and renames, so a crash leaves no half of a key.
fn write(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let temp = path.with_extension("tmp");
    let mut options = fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let mut file = options.open(&temp)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    drop(file);
    fs::rename(temp, path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_identity_stays_and_a_damaged_one_is_not_replaced() {
        let dir = tempfile::tempdir().unwrap();
        let first = load_or_create(dir.path()).unwrap().device_id();
        assert_eq!(load_or_create(dir.path()).unwrap().device_id(), first);

        let path = dir.path().join("identity.key");
        fs::write(&path, b"short").unwrap();
        assert!(load_or_create(dir.path()).is_err());
        assert_eq!(fs::read(&path).unwrap(), b"short");
    }
}
