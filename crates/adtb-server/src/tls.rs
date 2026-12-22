//! A TCP listener's TLS: TLS 1.3 only, ALPN `adt` required, and a client certificate taken in
//! the handshake but trusted or refused only as a Hello names the `certificate` mechanism.

use std::io::{Read, Write};
use std::sync::Arc;
use std::time::SystemTime;

use adtb_wire::cert::Name;
use rustls::client::danger::HandshakeSignatureValid;
use rustls::crypto::{CryptoProvider, verify_tls12_signature, verify_tls13_signature};
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, UnixTime};
use rustls::server::danger::{ClientCertVerified, ClientCertVerifier};
use rustls::server::{
    ClientHello, NoServerSessionStorage, ResolvesServerCert, WebPkiClientVerifier,
};
use rustls::sign::CertifiedKey;
use rustls::{
    DigitallySignedStruct, DistinguishedName, RootCertStore, ServerConfig, ServerConnection,
    SignatureScheme,
};

/// The ALPN protocol id of the protocol.
pub const ALPN: &[u8] = b"adt";

/// The TLS a TCP listener serves.
#[derive(Clone, Debug)]
pub struct Tls {
    config: Arc<ServerConfig>,
    /// The verifier of client certificates over the trusted authorities, none when none is.
    clients: Option<Arc<dyn ClientCertVerifier>>,
    /// The `tls-server-end-point` binding data of its certificate.
    binding: Arc<[u8]>,
}

/// What a TLS connection's handshake established.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Secured {
    /// The channel binding data SCRAM with channel binding binds to.
    pub binding: Arc<[u8]>,
    /// The subject of the client's certificate when it presented one that a trusted authority
    /// issued and that is valid now.
    pub client: Option<Name>,
}

fn provider() -> Arc<CryptoProvider> {
    Arc::new(rustls::crypto::ring::default_provider())
}

impl Tls {
    /// Returns the TLS of the certificate chain `chain`, its end entity first, and its key `key`,
    /// trusting the client certificates the authorities `clients` issue.
    ///
    /// Errors: why the chain, the key or an authority does not load.
    pub fn new(
        chain: Vec<CertificateDer<'static>>,
        key: PrivateKeyDer<'static>,
        clients: Vec<CertificateDer<'static>>,
    ) -> Result<Tls, String> {
        let provider = provider();
        let first = chain.first().ok_or("the certificate chain is empty")?;
        let binding = adtb_wire::cert::end_point(first)
            .ok_or("the certificate's signature algorithm names no hash for channel binding")?;
        let certified = CertifiedKey::from_der(chain, key, &provider)
            .map_err(|e| format!("the certificate and key do not load: {e}"))?;
        let verifier = if clients.is_empty() {
            None
        } else {
            let mut roots = RootCertStore::empty();
            for c in clients {
                (roots.add(c)).map_err(|e| format!("a client authority does not load: {e}"))?;
            }
            let built = WebPkiClientVerifier::builder_with_provider(roots.into(), provider.clone())
                .build()
                .map_err(|e| format!("the client authorities do not load: {e}"))?;
            Some(built)
        };
        let mut config = ServerConfig::builder_with_provider(provider.clone())
            .with_protocol_versions(&[&rustls::version::TLS13])
            .map_err(|e| e.to_string())?
            .with_client_cert_verifier(Arc::new(Deferred { provider }))
            .with_cert_resolver(Arc::new(Alpn(Arc::new(certified))));
        config.alpn_protocols = vec![ALPN.to_vec()];
        config.send_tls13_tickets = 0;
        config.session_storage = Arc::new(NoServerSessionStorage {});
        Ok(Tls {
            config: Arc::new(config),
            clients: verifier,
            binding: binding.into(),
        })
    }

    /// Returns the TLS of the PEM certificate chain `chain`, the PEM key `key` and the PEM client
    /// authorities `clients`, as [`Tls::new`] states.
    pub fn from_pem(chain: &[u8], key: &[u8], clients: &[u8]) -> Result<Tls, String> {
        let certs = |pem: &[u8], what: &str| {
            CertificateDer::pem_slice_iter(pem)
                .collect::<Result<Vec<_>, _>>()
                .map_err(|e| format!("{what} does not read as PEM certificates: {e}"))
        };
        let key = PrivateKeyDer::from_pem_slice(key)
            .map_err(|e| format!("the key does not read as a PEM private key: {e}"))?;
        Tls::new(
            certs(chain, "the certificate chain")?,
            key,
            certs(clients, "the client authorities")?,
        )
    }
}

/// The resolver of the one certificate, for a client that offers ALPN; a client offering none
/// fails the handshake.
#[derive(Debug)]
struct Alpn(Arc<CertifiedKey>);

impl ResolvesServerCert for Alpn {
    fn resolve(&self, hello: ClientHello<'_>) -> Option<Arc<CertifiedKey>> {
        let offered = hello.alpn()?.any(|p| p == ALPN);
        offered.then(|| self.0.clone())
    }
}

/// A verifier that asks for a client certificate and checks its possession of the key, leaving
/// whether it is trusted to the mechanism a Hello names.
#[derive(Debug)]
struct Deferred {
    provider: Arc<CryptoProvider>,
}

impl ClientCertVerifier for Deferred {
    fn client_auth_mandatory(&self) -> bool {
        false
    }

    fn root_hint_subjects(&self) -> &[DistinguishedName] {
        &[]
    }

    fn verify_client_cert(
        &self,
        _: &CertificateDer<'_>,
        _: &[CertificateDer<'_>],
        _: UnixTime,
    ) -> Result<ClientCertVerified, rustls::Error> {
        Ok(ClientCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        let algs = &self.provider.signature_verification_algorithms;
        verify_tls12_signature(message, cert, dss, algs)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        let algs = &self.provider.signature_verification_algorithms;
        verify_tls13_signature(message, cert, dss, algs)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.provider
            .signature_verification_algorithms
            .supported_schemes()
    }
}

/// The TLS session of one connection over its socket's bytes.
pub(crate) struct Session {
    conn: ServerConnection,
    tls: Tls,
    /// The records not yet sent.
    raw: Vec<u8>,
    /// The plaintext bytes sealed into `raw`, sent once `raw` is.
    carried: u64,
    closing: bool,
}

/// The TLS of a connection failed: its alert, if any, is queued, and it reads nothing more.
pub(crate) struct Failed;

impl Session {
    pub(crate) fn new(tls: &Tls) -> Result<Session, rustls::Error> {
        Ok(Session {
            conn: ServerConnection::new(tls.config.clone())?,
            tls: tls.clone(),
            raw: Vec::new(),
            carried: 0,
            closing: false,
        })
    }

    /// Take the received records `bytes`, appending their plaintext to `plain`. Returns true once
    /// the peer has closed the session.
    pub(crate) fn received(
        &mut self,
        mut bytes: &[u8],
        plain: &mut Vec<u8>,
    ) -> Result<bool, Failed> {
        let mut closed = false;
        while !bytes.is_empty() && !closed {
            let read = self.conn.read_tls(&mut bytes);
            let processed = read.is_ok() && self.conn.process_new_packets().is_ok();
            if !processed {
                self.flush();
                return Err(Failed);
            }
            closed = self.drain(plain)?;
        }
        self.flush();
        Ok(closed)
    }

    /// Move the plaintext decrypted so far to `plain`. Returns true once the peer has closed
    /// the session.
    fn drain(&mut self, plain: &mut Vec<u8>) -> Result<bool, Failed> {
        let mut chunk = [0; 4096];
        loop {
            match self.conn.reader().read(&mut chunk) {
                Ok(0) => return Ok(true),
                Ok(n) => plain.extend_from_slice(&chunk[..n]),
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => return Ok(false),
                Err(_) => return Err(Failed),
            }
        }
    }

    /// Returns what the handshake established once it has completed, a client certificate
    /// trusted at `now`.
    pub(crate) fn secured(&self, now: SystemTime) -> Option<Secured> {
        if self.conn.is_handshaking() {
            return None;
        }
        let since = now
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap_or_default();
        let client = match (self.conn.peer_certificates(), &self.tls.clients) {
            (Some([leaf, rest @ ..]), Some(v)) => v
                .verify_client_cert(leaf, rest, UnixTime::since_unix_epoch(since))
                .ok()
                .and_then(|_| adtb_wire::cert::subject(leaf)),
            _ => None,
        };
        Some(Secured {
            binding: self.tls.binding.clone(),
            client,
        })
    }

    /// Seal at most `most` bytes from the front of `out` once the handshake has completed and the
    /// records before are sent, and returns the records to send.
    pub(crate) fn seal(&mut self, out: &mut Vec<u8>, most: usize) -> &[u8] {
        if self.raw.is_empty() && !self.conn.is_handshaking() && !self.closing {
            let n = out.len().min(most);
            let taken = self.conn.writer().write(&out[..n]).unwrap_or(0);
            out.drain(..taken);
            self.carried += taken as u64;
        }
        self.flush();
        &self.raw
    }

    /// Queue the session's close_notify, once.
    pub(crate) fn close(&mut self) {
        if !self.closing {
            self.closing = true;
            self.conn.send_close_notify();
            self.flush();
        }
    }

    /// Returns whether records wait to be sent.
    pub(crate) fn unsent(&self) -> bool {
        !self.raw.is_empty()
    }

    /// Take the count `n` of its records sent. Returns the plaintext bytes now sent.
    pub(crate) fn sent(&mut self, n: usize) -> u64 {
        self.raw.drain(..n);
        if self.raw.is_empty() {
            std::mem::take(&mut self.carried)
        } else {
            0
        }
    }

    fn flush(&mut self) {
        while self.conn.wants_write() {
            if self.conn.write_tls(&mut self.raw).is_err() {
                return;
            }
        }
    }
}

#[cfg(test)]
#[path = "tests/tls.rs"]
mod tests;
