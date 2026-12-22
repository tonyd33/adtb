//! Authentication over the simulated network: peer and SCRAM without channel binding on a Unix
//! socket, and certificate and SCRAM with channel binding over TLS on TCP, through the Rust
//! client. Each expected
//! outcome is the one wire.md 3.3 and security.md 2.2 state: Ready for a proven role, and one
//! `AuthFailed` with no detail for every failure.

use std::time::SystemTime;

use adtb_client as client;
use adtb_server::Tls;
use adtb_testkit::certs::{Cert, Profile, always};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};

use super::*;

const PASSWORD: &str = "pencil";

/// The certificates of a run: the authority the server trusts, the server's, and the clients'.
struct Certs {
    ca: Cert,
    server: Cert,
    /// Mapped to `web` by `CN=*.web.internal`.
    mapped: Cert,
    /// Matched by no rule.
    unmapped: Cert,
    /// Mapped by its subject, but issued by an authority the server does not trust.
    untrusted: Cert,
    /// Mapped by its subject, but expired at `now`.
    expired: Cert,
    /// `CN=evil,O=x.web.internal`, whose text the pattern's `*` matches across a `,`.
    across_names: Cert,
    /// `CN=evil+OU=x.web.internal`, whose text the pattern's `*` matches across a `+`.
    across_attributes: Cert,
}

impl Certs {
    fn new(now: SystemTime) -> Certs {
        let (not_before, not_after) = always();
        let [server_cn, app, intruder] = [
            [("CN", "db.test")],
            [("CN", "app.web.internal")],
            [("CN", "intruder.example")],
        ];
        let across_names = [("O", "x.web.internal"), ("CN", "evil")];
        let across_attributes = [("CN", "evil"), ("+OU", "x.web.internal")];
        let profile = |subject| Profile {
            subject,
            dns: None,
            not_before,
            not_after,
        };
        let ca = Cert::authority("adtb test authority");
        let server = ca.issue(&Profile {
            dns: Some("db.test"),
            ..profile(&server_cn)
        });
        let stranger = Cert::authority("adtb test authority");
        Certs {
            server,
            mapped: ca.issue(&profile(&app)),
            unmapped: ca.issue(&profile(&intruder)),
            untrusted: stranger.issue(&profile(&app)),
            expired: ca.issue(&Profile {
                not_after: now - Duration::from_secs(86_400),
                ..profile(&app)
            }),
            across_names: ca.issue(&profile(&across_names)),
            across_attributes: ca.issue(&profile(&across_attributes)),
            ca,
        }
    }
}

fn der(c: &Cert) -> CertificateDer<'static> {
    CertificateDer::from(c.der.clone())
}

fn key(c: &Cert) -> PrivateKeyDer<'static> {
    PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(c.key.clone()))
}

/// How one attempt connects.
#[derive(Clone, Copy, Debug)]
enum Via {
    Unix,
    /// TLS presenting no certificate.
    Tls,
    /// TLS presenting the certificate the closure picks.
    TlsAs(fn(&Certs) -> &Cert),
}

/// One attempt and the outcome the spec states for it: `true` for Ready.
struct Attempt {
    name: &'static str,
    via: Via,
    mechanism: &'static str,
    role: &'static str,
    password: Option<&'static str>,
    ready: bool,
}

const fn attempt(
    name: &'static str,
    via: Via,
    mechanism: &'static str,
    role: &'static str,
    password: Option<&'static str>,
    ready: bool,
) -> Attempt {
    Attempt {
        name,
        via,
        mechanism,
        role,
        password,
        ready,
    }
}

const SCRAM: &str = "SCRAM-SHA-256";
const PLUS: &str = "SCRAM-SHA-256-PLUS";
const CERT: &str = "certificate";

const ATTEMPTS: &[Attempt] = &[
    attempt("peer, mapped", Via::Unix, "peer", "web", None, true),
    attempt("peer, wrong role", Via::Unix, "peer", "owner", None, false),
    attempt(
        "SCRAM, right password",
        Via::Unix,
        SCRAM,
        "web",
        Some(PASSWORD),
        true,
    ),
    attempt(
        "SCRAM, wrong password",
        Via::Unix,
        SCRAM,
        "web",
        Some("pencil "),
        false,
    ),
    attempt(
        "SCRAM, no such role",
        Via::Unix,
        SCRAM,
        "nobody",
        Some(PASSWORD),
        false,
    ),
    attempt(
        "SCRAM, role without a password",
        Via::Unix,
        SCRAM,
        "owner",
        Some(""),
        false,
    ),
    attempt(
        "SCRAM, dropped role",
        Via::Unix,
        SCRAM,
        "gone",
        Some(PASSWORD),
        false,
    ),
    attempt(
        "SCRAM-PLUS on a Unix socket",
        Via::Unix,
        PLUS,
        "web",
        Some(PASSWORD),
        false,
    ),
    attempt(
        "certificate on a Unix socket",
        Via::Unix,
        CERT,
        "web",
        None,
        false,
    ),
    attempt(
        "SCRAM-PLUS, right password",
        Via::Tls,
        PLUS,
        "web",
        Some(PASSWORD),
        true,
    ),
    attempt(
        "SCRAM-PLUS, wrong password",
        Via::Tls,
        PLUS,
        "web",
        Some("Pencil"),
        false,
    ),
    attempt(
        "SCRAM-PLUS, dropped role",
        Via::Tls,
        PLUS,
        "gone",
        Some(PASSWORD),
        false,
    ),
    attempt(
        "SCRAM without binding over TLS",
        Via::Tls,
        SCRAM,
        "web",
        Some(PASSWORD),
        false,
    ),
    attempt("peer over TLS", Via::Tls, "peer", "web", None, false),
    attempt(
        "certificate, none presented",
        Via::Tls,
        CERT,
        "web",
        None,
        false,
    ),
    attempt(
        "certificate, mapped",
        Via::TlsAs(|c| &c.mapped),
        CERT,
        "web",
        None,
        true,
    ),
    attempt(
        "certificate, wrong role",
        Via::TlsAs(|c| &c.mapped),
        CERT,
        "owner",
        None,
        false,
    ),
    attempt(
        "certificate, no mapping",
        Via::TlsAs(|c| &c.unmapped),
        CERT,
        "web",
        None,
        false,
    ),
    attempt(
        "certificate, untrusted",
        Via::TlsAs(|c| &c.untrusted),
        CERT,
        "web",
        None,
        false,
    ),
    attempt(
        "certificate, expired",
        Via::TlsAs(|c| &c.expired),
        CERT,
        "web",
        None,
        false,
    ),
    attempt(
        "certificate, a wildcard across relative names",
        Via::TlsAs(|c| &c.across_names),
        CERT,
        "web",
        None,
        false,
    ),
    attempt(
        "certificate, a wildcard across attributes",
        Via::TlsAs(|c| &c.across_attributes),
        CERT,
        "web",
        None,
        false,
    ),
    attempt(
        "certificate, dropped role",
        Via::TlsAs(|c| &c.mapped),
        CERT,
        "gone",
        None,
        false,
    ),
];

/// Returns a database whose role `web` has a password and is mapped from the Unix user `tester`
/// on `local` and from `CN=*.web.internal` on `tls`, and whose role `gone` had both and was
/// dropped.
fn database(rt: &SimRuntime) -> Database<SimRuntime> {
    let at = |log: &[&str]| {
        open::opened(
            rt,
            "auth.adt",
            &Log::new(log.iter().copied()),
            &open::options(2),
        )
    };
    let db = at(&LOG[..1]);
    db.role_authority().create_role("web").expect("the role");
    db.close().expect("it closes");
    let db = at(LOG);
    let a = db.role_authority();
    a.grant_capability("web", adtb::Capability::Adhoc, false)
        .expect("the capability");
    a.create_role("gone").expect("the role");
    for role in ["web", "gone"] {
        a.set_password(role, PASSWORD).expect("the password");
        a.map_peer("test*", "local", role).expect("the mapping");
        a.map_peer("CN=*.web.internal", "tls", role)
            .expect("the mapping");
    }
    a.drop_role("gone").expect("it drops");
    write(&db, "insert shop::customers { name: \"ann\" }");
    db
}

fn options(a: &Attempt, certs: &Certs) -> client::Options {
    let roots = [der(&certs.ca)];
    let tls = match a.via {
        Via::Unix => None,
        Via::Tls => Some(client::Tls::new(&roots, "db.test", None)),
        Via::TlsAs(pick) => {
            let c = pick(certs);
            Some(client::Tls::new(
                &roots,
                "db.test",
                Some((vec![der(c)], key(c))),
            ))
        }
    };
    client::Options {
        mechanism: a.mechanism.to_owned(),
        password: a.password.map(|p| client::Password(p.to_owned())),
        tls: tls.map(|t| t.expect("the client's TLS loads")),
        wait: WAIT,
        ..client::Options::peer(a.role, None)
    }
}

/// Returns what attempt `a` got: the names a text call read once Ready, or the refusal.
fn attempt_once(
    rt: &SimRuntime,
    addr: &Addr,
    a: &Attempt,
    certs: &Certs,
) -> Result<Vec<String>, client::Error> {
    let mut c = client::Client::connect(rt, addr, &options(a, certs))?;
    let reply = c.call_text(
        "from c in shop::customers select c.name",
        Vec::new(),
        CallOptions::default(),
    )?;
    let rows = (reply.results.iter()).flat_map(|r| r.elements(&Type::Text).expect("the rows read"));
    let names = texts(rows.collect());
    c.goodbye()?;
    Ok(names)
}

#[test]
fn each_mechanism_proves_its_role_on_its_transport_and_every_failure_answers_one_auth_failed() {
    let outcome = Sim::new(7, adtb_sim::Config::default()).run(|rt| {
        let db = database(&rt);
        rt.set_user(1000, "tester");
        let certs = Certs::new(rt.wall());
        let config = Arc::new(Config {
            db: db.clone(),
            database: "auth".into(),
            release: "adtb test".into(),
            max_frame: 1 << 16,
            max_streams: MAX_STREAMS,
            max_message: 1 << 20,
        });
        let sched = db.scheduler().expect("the scheduler");
        let server = Server::new(rt.clone(), sched, move || {
            Box::new(Wire::new(config.clone()))
        });
        let unix = (server.listen(
            Addr::Unix(PathBuf::from("/run/adtb/auth.sock")),
            Settings::default(),
        ))
        .expect("the Unix socket listens");
        let tls = Tls::new(
            vec![der(&certs.server)],
            key(&certs.server),
            vec![der(&certs.ca)],
        )
        .expect("the server's TLS loads");
        let settings = Settings {
            name: Arc::from("tls"),
            tls: Some(tls),
            ..Settings::default()
        };
        let tcp = (server.listen(Addr::Tcp("127.0.0.1:0".parse().unwrap()), settings))
            .expect("the TLS listener listens");
        let (mut server, mut db) = (Unwound::new(server), Unwound::new(db));
        let mut readies = 0;
        for a in ATTEMPTS {
            let addr = if matches!(a.via, Via::Unix) {
                &unix
            } else {
                &tcp
            };
            let got = attempt_once(&rt, addr, a, &certs);
            if a.ready {
                assert_eq!(Ok(vec!["ann".to_owned()]), got, "{}", a.name);
                readies += 1;
            } else {
                let failed = Refused {
                    reason: Refusal::AuthFailed,
                    message: String::new(),
                };
                assert_eq!(Err(client::Error::Handshake(failed)), got, "{}", a.name);
            }
        }
        assert_eq!(4, readies, "a proven role of each mechanism");
        for mechanism in [SCRAM, PLUS] {
            let opts = client::Options {
                mechanism: mechanism.to_owned(),
                password: Some(client::Password(PASSWORD.to_owned())),
                wait: WAIT,
                ..client::Options::peer("web", None)
            };
            let got = client::Client::connect(&rt, &tcp, &opts).map(|_| ());
            let refused = Err(client::Error::Plaintext);
            assert_eq!(refused, got, "{mechanism} over TCP without TLS");
        }
        shut(&rt, server.get(), Ending::Shutdown);
        drop(server.take());
        db.take().close().expect("it closes");
    });
    assert_eq!(Outcome::Finished, outcome);
}
