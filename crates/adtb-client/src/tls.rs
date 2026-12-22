//! A client's TLS: TLS 1.3 offering ALPN `adt`, trusting only the authorities its caller gives,
//! with a client certificate for the `certificate` mechanism.

use std::sync::Arc;

use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, ServerName};
use rustls::{ClientConfig, ClientConnection, RootCertStore};

/// The TLS a client begins a TCP connection with.
#[derive(Clone, Debug)]
pub struct Tls {
    config: Arc<ClientConfig>,
    name: ServerName<'static>,
}

impl Tls {
    /// Returns the TLS of a connection to the server named `name`, a DNS name or an IP address,
    /// trusting the server certificates the authorities `roots` issue, presenting the
    /// certificate chain and key `identity` when given.
    ///
    /// Errors: why a root, the name or the identity does not load.
    pub fn new(
        roots: &[CertificateDer<'static>],
        name: &str,
        identity: Option<(Vec<CertificateDer<'static>>, PrivateKeyDer<'static>)>,
    ) -> Result<Tls, String> {
        let mut store = RootCertStore::empty();
        for r in roots {
            store
                .add(r.clone())
                .map_err(|e| format!("a root does not load: {e}"))?;
        }
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let builder = ClientConfig::builder_with_provider(provider)
            .with_protocol_versions(&[&rustls::version::TLS13])
            .map_err(|e| e.to_string())?
            .with_root_certificates(store);
        let mut config = match identity {
            Some((chain, key)) => builder
                .with_client_auth_cert(chain, key)
                .map_err(|e| format!("the client certificate does not load: {e}"))?,
            None => builder.with_no_client_auth(),
        };
        config.alpn_protocols = vec![b"adt".to_vec()];
        config.resumption = rustls::client::Resumption::disabled();
        let name = ServerName::try_from(name.to_owned())
            .map_err(|e| format!("{name} names no server: {e}"))?;
        Ok(Tls {
            config: Arc::new(config),
            name,
        })
    }

    /// Returns the TLS of a connection to the server named `name` as [`Tls::new`] does, with no
    /// client certificate, trusting the authorities whose PEM certificates `roots` holds.
    ///
    /// Errors: why `roots` holds no certificate or does not read, or why the name does not load.
    pub fn from_pem(roots: &[u8], name: &str) -> Result<Tls, String> {
        let roots = CertificateDer::pem_slice_iter(roots)
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| format!("the authorities do not read as PEM certificates: {e}"))?;
        if roots.is_empty() {
            return Err("the authorities hold no PEM certificate".to_owned());
        }
        Tls::new(&roots, name, None)
    }

    pub(crate) fn connection(&self) -> Result<ClientConnection, String> {
        ClientConnection::new(self.config.clone(), self.name.clone()).map_err(|e| e.to_string())
    }
}

/// A password, which no `Debug` prints.
#[derive(Clone, PartialEq, Eq)]
pub struct Password(pub String);

impl std::fmt::Debug for Password {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Password(..)")
    }
}
