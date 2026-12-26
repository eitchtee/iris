//! TLS 1.3 with a certificate the host signs itself, which clients pin by its fingerprint.

use std::{path::Path, sync::Arc};

use iris_proto::protocol::QUIC_ALPN;
use tokio_rustls::rustls::{
    self,
    pki_types::{pem::PemObject, CertificateDer, PrivateKeyDer},
};

use crate::{storage, HostError};

pub struct TlsIdentity {
    pub(crate) config: Arc<rustls::ServerConfig>,
    pub(crate) quic_config: rustls::ServerConfig,
    pub fingerprint: String,
}

/// SHA-256 of a certificate in lowercase hex, for a client to pin the host's.
pub fn certificate_fingerprint(certificate: &CertificateDer) -> String {
    iris_proto::auth::content_sha256(certificate)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// Loads the host's certificate from `data_dir`, making it on first use.
///
/// `extra_hosts` only go into a new certificate: replacing it would break every client's pin.
pub fn load_or_create(data_dir: &Path, extra_hosts: &[String]) -> Result<TlsIdentity, HostError> {
    let path = data_dir.join("tls.pem");
    let pem = storage::read_or_create(&path, || self_signed(extra_hosts))?;
    let corrupt = |reason: String| HostError::Corrupt {
        path: path.clone(),
        reason,
    };
    let certificate = CertificateDer::from_pem_slice(&pem).map_err(|e| corrupt(e.to_string()))?;
    let key = PrivateKeyDer::from_pem_slice(&pem).map_err(|e| corrupt(e.to_string()))?;
    let fingerprint = certificate_fingerprint(&certificate);

    // Deprecated for lacking post-quantum key exchange; the alternative needs a C toolchain.
    #[allow(deprecated)]
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let mut config = rustls::ServerConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13])
        .map_err(|e| HostError::Tls(e.to_string()))?
        .with_no_client_auth()
        .with_single_cert(vec![certificate], key)
        .map_err(|e| corrupt(e.to_string()))?;
    // WebSockets are opened over HTTP/1.1.
    config.alpn_protocols = vec![b"http/1.1".to_vec()];
    let mut quic_config = config.clone();
    quic_config.alpn_protocols = vec![QUIC_ALPN.to_vec()];
    Ok(TlsIdentity {
        config: Arc::new(config),
        quic_config,
        fingerprint,
    })
}

/// The certificate and its key, in one PEM file.
fn self_signed(extra_hosts: &[String]) -> Result<Vec<u8>, HostError> {
    let mut names: Vec<String> = ["localhost", "127.0.0.1", "::1"].map(Into::into).into();
    let hostname = gethostname::gethostname().to_string_lossy().into_owned();
    // Certificates can't hold other names, and Windows allows them.
    if hostname.is_ascii() && !hostname.is_empty() {
        names.push(hostname);
    }
    names.extend_from_slice(extra_hosts);
    names.sort();
    names.dedup();
    let made = rcgen::generate_simple_self_signed(names)
        .map_err(|e| HostError::Tls(format!("cannot make a certificate: {e}")))?;
    Ok((made.cert.pem() + &made.key_pair.serialize_pem()).into_bytes())
}
