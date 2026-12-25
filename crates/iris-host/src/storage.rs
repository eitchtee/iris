//! Files in the data directory. They are written whole or not at all, and on Unix only their
//! owner can read them (on Windows they inherit the per-user directory's permissions).

use std::{
    io::{self, Write},
    path::{Path, PathBuf},
};

use tempfile::NamedTempFile;

use crate::HostError;

/// `%LOCALAPPDATA%\iris`, `~/Library/Application Support/iris` or `~/.config/iris`.
pub fn default_data_dir() -> Option<PathBuf> {
    #[cfg(windows)]
    let base = std::env::var_os("LOCALAPPDATA").map(PathBuf::from);
    #[cfg(target_os = "macos")]
    let base =
        std::env::var_os("HOME").map(|h| PathBuf::from(h).join("Library/Application Support"));
    #[cfg(not(any(windows, target_os = "macos")))]
    let base = std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config"));
    base.map(|b| b.join("iris"))
}

pub(crate) fn error(path: &Path) -> impl FnOnce(io::Error) -> HostError + '_ {
    move |source| HostError::Storage {
        path: path.into(),
        source,
    }
}

fn staged(path: &Path, data: &[u8]) -> io::Result<NamedTempFile> {
    let dir = path.parent().unwrap_or(Path::new("."));
    std::fs::create_dir_all(dir)?;
    let mut file = NamedTempFile::new_in(dir)?;
    file.write_all(data)?;
    file.as_file().sync_all()?;
    Ok(file)
}

pub(crate) fn replace(path: &Path, data: &[u8]) -> Result<(), HostError> {
    staged(path, data)
        .and_then(|file| Ok(file.persist(path)?))
        .map(drop)
        .map_err(error(path))
}

/// Reads `path`, first creating it from `make` if it is missing. Hosts starting together all
/// get the first one's content.
pub(crate) fn read_or_create(
    path: &Path,
    make: impl FnOnce() -> Result<Vec<u8>, HostError>,
) -> Result<Vec<u8>, HostError> {
    match std::fs::read(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        read => return read.map_err(error(path)),
    }
    let data = make()?;
    match staged(path, &data).and_then(|file| Ok(file.persist_noclobber(path)?)) {
        Err(e) if e.kind() != io::ErrorKind::AlreadyExists => Err(error(path)(e)),
        _ => std::fs::read(path).map_err(error(path)),
    }
}
