//! The [`Integrations`] that the app ships with.

pub mod decoder;
pub mod discovery;
pub mod files;
pub mod host;

use std::net::Ipv4Addr;

use tokio::runtime::Handle;

use crate::integration::Integrations;
use crate::state::Store;

pub fn all(store: &Store, runtime: &Handle) -> Integrations {
    // The window reports an identity that cannot be loaded.
    let own_id = store.load_or_create_identity().ok().map(|i| i.device_id());
    let host = host::HostSettings {
        data_dir: store.dir().into(),
        // Visible to the user, and apart from everything that was not meant to be shared.
        files_root: dirs::download_dir()
            .unwrap_or_else(|| store.dir().into())
            .join("Iris"),
        ip: Ipv4Addr::UNSPECIFIED.into(),
    };
    Integrations {
        decoder: Some(decoder::factory()),
        host: Some(Box::new(host::HostBridge::new(runtime, host))),
        discovery: discovery::watch(runtime, own_id),
        files: Some(Box::new(files::HttpFiles::new(runtime.clone()))),
    }
}
