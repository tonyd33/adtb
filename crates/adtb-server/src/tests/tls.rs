use std::sync::Arc;

use adtb_testkit::certs::{Cert, Profile, always};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, ServerName};
use rustls::{ClientConfig, ClientConnection, RootCertStore};

use super::{Session, Tls};

/// Returns whether a TLS 1.3 handshake offering ALPN `alpn` completes against `tls` in memory.
fn completes(tls: &Tls, ca: &Cert, alpn: Vec<Vec<u8>>) -> bool {
    let mut roots = RootCertStore::empty();
    roots.add(CertificateDer::from(ca.der.clone())).unwrap();
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let mut config = ClientConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13])
        .unwrap()
        .with_root_certificates(roots)
        .with_no_client_auth();
    config.alpn_protocols = alpn;
    let name = ServerName::try_from("db.test").unwrap();
    let mut client = ClientConnection::new(Arc::new(config), name).unwrap();
    let mut server = Session::new(tls).unwrap();
    for _ in 0..8 {
        let mut records = Vec::new();
        while client.wants_write() {
            client.write_tls(&mut records).unwrap();
        }
        if server.received(&records, &mut Vec::new()).is_err() {
            return false;
        }
        let mut back = &server.seal(&mut Vec::new(), 0).to_vec()[..];
        let n = back.len();
        server.sent(n);
        while !back.is_empty() {
            client.read_tls(&mut back).unwrap();
        }
        if client.process_new_packets().is_err() {
            return false;
        }
        if !client.is_handshaking() && server.secured(always().0).is_some() {
            return true;
        }
    }
    panic!("the handshake neither completes nor fails in 8 flights");
}

/// wire.md 1.2: the server refuses the TLS handshake of a client that offers no ALPN id or none
/// it serves.
#[test]
fn a_handshake_completes_only_for_a_client_offering_alpn_adt() {
    let (not_before, not_after) = always();
    let ca = Cert::authority("adtb test authority");
    let server = ca.issue(&Profile {
        subject: &[("CN", "db.test")],
        dns: Some("db.test"),
        not_before,
        not_after,
    });
    let key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(server.key.clone()));
    let tls = Tls::new(vec![CertificateDer::from(server.der)], key, Vec::new()).unwrap();
    assert!(completes(&tls, &ca, vec![b"adt".to_vec()]));
    assert!(completes(&tls, &ca, vec![b"h2".to_vec(), b"adt".to_vec()]));
    assert!(!completes(&tls, &ca, Vec::new()));
    assert!(!completes(&tls, &ca, vec![b"h2".to_vec()]));
}
