//! Authentication over the simulated network: peer and SCRAM without channel binding on a Unix
//! socket, and certificate and SCRAM with channel binding over TLS on TCP. Each attempt is
//! answered Ready for a proven role and one `AuthFailed` with no detail for every failure, and
//! writes one `Login` audit row.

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
            server: None,
            not_before,
            not_after,
        };
        let ca = Cert::authority("adtb test authority");
        let server = ca.issue(&Profile {
            server: Some("db.test"),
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

fn auth(mechanism: &str, password: Option<&str>) -> client::Auth {
    let password = password.map(|p| client::Password(p.to_owned()));
    match (mechanism, password) {
        ("peer", None) => client::Auth::Peer,
        ("certificate", None) => client::Auth::Certificate,
        (SCRAM, Some(p)) => client::Auth::Scram(p),
        (PLUS, Some(p)) => client::Auth::ScramPlus(p),
        other => panic!("no way to prove a role: {other:?}"),
    }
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
        auth: auth(a.mechanism, a.password),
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

/// Returns the `Login` row attempt `a` writes, as [`logins`] prints it: the role its Hello names,
/// `Service` of that role once proven and `Anonymous` otherwise, the mechanism, the listener and
/// the outcome.
fn login_row(a: &Attempt) -> String {
    let (principal, outcome) = if a.ready {
        (
            format!("\"Service {{ name: \\\"{}\\\" }}\"", a.role),
            "Succeeded",
        )
    } else {
        (
            "\"Anonymous\"".to_owned(),
            "Failed { error: Rejected { reason: AuthFailed } }",
        )
    };
    let listener = if matches!(a.via, Via::Unix) {
        "local"
    } else {
        "tls"
    };
    format!(
        "{{ role: \"{}\", principal: {principal}, source: \"{}\", listener: \"{listener}\", outcome: {outcome} }}",
        a.role, a.mechanism
    )
}

/// Returns each `Login` row of `db`, in the order of their sequence numbers.
fn logins(db: &Database<SimRuntime>) -> Vec<String> {
    let text = "from a in catalog::audit.Login select { seq: a.seq, row: { role: a.role, \
        principal: a.principal, source: a.source, listener: a.listener, outcome: a.outcome } }";
    let mut rows: Vec<(u64, String)> = adtb_simkit::api::query(db, text)
        .into_iter()
        .map(|r| {
            let (seq, row) = r.split_once(", row: ").expect("a seq and a row");
            let seq = seq
                .trim_start_matches("{ seq: audit.key(")
                .trim_end_matches(')');
            let row = row.strip_suffix(" }").expect("the record closes");
            (seq.parse().expect("a seq"), row.to_owned())
        })
        .collect();
    rows.sort();
    rows.into_iter().map(|(_, row)| row).collect()
}

/// A server of [`database`] on a Unix socket listener `local` and a TLS listener `tls`.
struct Served {
    server: Unwound<Server<SimRuntime>>,
    db: Unwound<Database<SimRuntime>>,
    unix: Addr,
    tcp: Addr,
    certs: Certs,
}

impl Served {
    fn start(rt: &SimRuntime) -> Served {
        let db = database(rt);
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
            Endpoint::Unix(PathBuf::from("/run/adtb/auth.sock")),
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
            ..Settings::default()
        };
        let at = Endpoint::Tcp("127.0.0.1:0".parse().unwrap(), tls);
        let tcp = (server.listen(at, settings)).expect("the TLS listener listens");
        Served {
            server: Unwound::new(server),
            db: Unwound::new(db),
            unix,
            tcp,
            certs,
        }
    }

    fn stop(mut self, rt: &SimRuntime) {
        shut(rt, self.server.get(), Ending::Shutdown);
        drop(self.server.take());
        self.db.take().close().expect("it closes");
    }
}

#[test]
fn each_mechanism_proves_its_role_on_its_transport_and_every_failure_answers_one_auth_failed() {
    let outcome = Sim::new(7, adtb_sim::Config::default()).run(|rt| {
        let served = Served::start(&rt);
        let (unix, tcp, certs) = (&served.unix, &served.tcp, &served.certs);
        let mut readies = 0;
        for a in ATTEMPTS {
            let addr = if matches!(a.via, Via::Unix) {
                unix
            } else {
                tcp
            };
            let got = attempt_once(&rt, addr, a, certs);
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
        let logged: Vec<String> = ATTEMPTS.iter().map(login_row).collect();
        assert_eq!(
            logged,
            logins(served.db.get()),
            "one Login row per attempt, in order"
        );
        for mechanism in [SCRAM, PLUS] {
            let opts = client::Options {
                auth: auth(mechanism, Some(PASSWORD)),
                wait: WAIT,
                ..client::Options::peer("web", None)
            };
            let got = client::Client::connect(&rt, tcp, &opts).map(|_| ());
            let refused = Err(client::Error::Plaintext);
            assert_eq!(refused, got, "{mechanism} over TCP without TLS");
        }
        served.stop(&rt);
    });
    assert_eq!(Outcome::Finished, outcome);
}

/// Returns the decoy verifier `db` checks an exchange as `role` against.
#[track_caller]
fn decoy_of(db: &Database<SimRuntime>, role: &str) -> adtb_wire::scram::Verifier {
    match db.role_authority().verifier(role) {
        Ok(adtb::Credential::Decoy(v)) => v,
        other => panic!("role `{role}` has a decoy, not {other:?}"),
    }
}

/// The decoy of a role without a verifier is kept by the file: the same on every attempt, after a
/// reopen and in a restore of a dump holding the security section; another file's differs, and
/// the role's password does not prove it.
#[test]
fn a_missing_roles_decoy_is_the_same_across_attempts_a_reopen_and_a_restore() {
    let outcome = Sim::new(11, adtb_sim::Config::default()).run(|rt| {
        let opts = OpenOptions {
            export_roots: vec![PathBuf::from("out")],
            ..open::options(2)
        };
        let log = Log::new(LOG[..1].iter().copied());
        let db = open::opened(&rt, "decoy.adt", &log, &opts);
        db.role_authority().create_role("web").expect("the role");
        let first = decoy_of(&db, "nobody");
        assert_eq!(first, decoy_of(&db, "nobody"), "a second attempt");
        assert_ne!(first, decoy_of(&db, "web"), "a decoy names its role");
        let proven = adtb_wire::scram::Verifier::new(PASSWORD, &first.salt, first.iterations);
        assert_ne!(proven, first, "a password proves no decoy");
        let dumped = db.query_text("dump to \"out/d\"", &[], &adtb::CallOptions::default());
        dumped.expect("the owner dumps");
        db.close().expect("it closes");
        let db = open::opened(&rt, "decoy.adt", &log, &opts);
        assert_eq!(first, decoy_of(&db, "nobody"), "after a reopen");
        db.close().expect("it closes");
        let no_create = OpenOptions {
            create: None,
            ..opts.clone()
        };
        let archive = adtb::ArchiveTarget::path("out/d").expect("a path");
        adtb::restore_in(
            rt.clone(),
            &archive,
            "copy.adt",
            adtb::RestorePoint::Latest,
            &no_create,
        )
        .expect("the dump restores");
        let copy = open::opened(&rt, "copy.adt", &log, &no_create);
        assert_eq!(first, decoy_of(&copy, "nobody"), "after a restore");
        copy.close().expect("it closes");
        let other = open::opened(&rt, "other.adt", &log, &opts);
        assert_ne!(first, decoy_of(&other, "nobody"), "in another file");
        other.close().expect("it closes");
    });
    assert_eq!(Outcome::Finished, outcome);
}

/// A connection whose frames the test writes by hand.
trait ByHand {
    fn put(&mut self, bytes: &[u8]);
    fn answer(&mut self) -> Message;
}

impl ByHand for Client {
    fn put(&mut self, bytes: &[u8]) {
        self.send(bytes);
    }

    fn answer(&mut self) -> Message {
        self.next()
    }
}

/// A [`Client`] through TLS, trusting `ca` for `db.test` and presenting no certificate.
struct Sealed {
    raw: Client,
    tls: rustls::ClientConnection,
}

impl Sealed {
    fn connect(rt: &SimRuntime, addr: &Addr, ca: &Cert) -> Sealed {
        let mut roots = rustls::RootCertStore::empty();
        roots.add(der(ca)).expect("the authority loads");
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let mut config = rustls::ClientConfig::builder_with_provider(provider)
            .with_protocol_versions(&[&rustls::version::TLS13])
            .expect("TLS 1.3")
            .with_root_certificates(roots)
            .with_no_client_auth();
        config.alpn_protocols = vec![b"adt".to_vec()];
        let name = rustls::pki_types::ServerName::try_from("db.test").expect("a name");
        let tls = rustls::ClientConnection::new(Arc::new(config), name).expect("a session");
        let mut s = Sealed {
            raw: Client::connect(rt, addr),
            tls,
        };
        while s.tls.is_handshaking() {
            s.flush();
            s.pull();
        }
        s.flush();
        s
    }

    fn flush(&mut self) {
        let mut records = Vec::new();
        while self.tls.wants_write() {
            self.tls.write_tls(&mut records).expect("records write");
        }
        if !records.is_empty() {
            self.raw.send(&records);
        }
    }

    /// Read the records one receive gets and decode the frames they hold.
    fn pull(&mut self) {
        let by = self.raw.rt.now() + WAIT;
        let bytes = self.raw.recv(by).expect("the server's records arrive");
        let mut at = &bytes[..];
        while !at.is_empty() {
            self.tls.read_tls(&mut at).expect("the records read");
        }
        self.tls.process_new_packets().expect("the records open");
        let mut plain = Vec::new();
        match std::io::Read::read_to_end(&mut self.tls.reader(), &mut plain) {
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {}
            Err(e) => panic!("the plaintext reads: {e}"),
        }
        self.raw.take(&plain);
    }
}

impl ByHand for Sealed {
    fn put(&mut self, bytes: &[u8]) {
        std::io::Write::write_all(&mut self.tls.writer(), bytes).expect("the plaintext writes");
        self.flush();
    }

    fn answer(&mut self) -> Message {
        loop {
            if let Some(m) = self.raw.got.pop_front() {
                return m;
            }
            self.pull();
        }
    }
}

/// What the server answered a SCRAM exchange written by hand.
struct Exchanged {
    /// The salt and iteration count of its AuthChallenge, as the server-first message states
    /// them.
    challenge: String,
    /// The message answering the client's final message.
    answer: Message,
}

/// Returns what the server answers an exchange of `mechanism` as `role` proving `password`, its
/// proof bound to the channel binding data `channel`.
fn exchange(
    rt: &SimRuntime,
    conn: &mut impl ByHand,
    (mechanism, role, password): (&str, &str, &str),
    channel: &[u8],
) -> Exchanged {
    let mut nonce = [0; adtb_wire::scram::NONCE];
    adtb::runtime::Entropy::fill(rt, &mut nonce);
    let (mut c, first) = adtb_wire::scram::Client::first(&nonce, mechanism == PLUS);
    let mut h = hello(None, mechanism, role);
    h.initial = first;
    let mut bytes = PREFACE.to_vec();
    bytes.extend(framed(
        0,
        Kind::Hello,
        &h.write().expect("the Hello encodes"),
    ));
    conn.put(&bytes);
    let m = conn.answer();
    assert_eq!(
        Kind::AuthChallenge,
        m.kind,
        "{role}: a challenge comes first"
    );
    let server_first = wire::read_auth(&m.body).expect("the challenge reads");
    let text = String::from_utf8(server_first.clone()).expect("the challenge is text");
    let (_, challenge) = text.split_once(",s=").expect("the challenge states a salt");
    let last = (c.last(password, &server_first, channel)).expect("the client answers");
    conn.put(&framed(0, Kind::AuthResponse, &wire::auth_body(&last)));
    Exchanged {
        challenge: challenge.to_owned(),
        answer: conn.answer(),
    }
}

/// Returns whether `m` is the handshake's `AuthFailed`, with no detail.
fn auth_failed(m: &Message) -> bool {
    let failed = Refused {
        reason: Refusal::AuthFailed,
        message: String::new(),
    };
    m.kind == Kind::Error && Refused::read(&m.body).is_ok_and(|r| r == failed)
}

/// The SCRAM failures of a Unix socket, each a role and a password: a wrong password, a role
/// that does not exist, one without a password and one dropped.
const FAILURES: [(&str, &str); 4] = [
    ("web", "pencil "),
    ("nobody", PASSWORD),
    ("owner", PASSWORD),
    ("gone", PASSWORD),
];

/// Every failed SCRAM attempt is challenged as a real role is, with the same challenge for a
/// missing role on each attempt, and is answered `AuthFailed` only after its proof; a proof bound
/// to another channel over TLS fails, and the same exchange bound to the server's certificate
/// succeeds.
#[test]
fn every_failed_scram_attempt_is_challenged_and_refused_alike_after_its_proof() {
    let outcome = Sim::new(5, adtb_sim::Config::default()).run(|rt| {
        let served = Served::start(&rt);
        let unix = |role, password| {
            let mut c = Client::connect(&rt, &served.unix);
            let got = exchange(&rt, &mut c, (SCRAM, role, password), &[]);
            c.close();
            got
        };
        let ready = unix("web", PASSWORD);
        assert_eq!(Kind::Ready, ready.answer.kind, "the right password");
        let shape = |challenge: &str| {
            let (salt, iterations) = challenge.split_once(",i=").expect("an iteration count");
            let salt = adtb_wire::scram::unbase64(salt).expect("a base64 salt");
            (salt.len(), iterations.to_owned())
        };
        for (role, password) in FAILURES {
            let got = unix(role, password);
            assert!(auth_failed(&got.answer), "{role}: {:?}", got.answer.kind);
            assert_eq!(shape(&ready.challenge), shape(&got.challenge), "{role}");
        }
        let first = unix("nobody", PASSWORD).challenge;
        assert_eq!(
            first,
            unix("nobody", PASSWORD).challenge,
            "a second attempt"
        );
        let tls = |channel: &[u8]| {
            let mut c = Sealed::connect(&rt, &served.tcp, &served.certs.ca);
            let got = exchange(&rt, &mut c, (PLUS, "web", PASSWORD), channel);
            c.raw.close();
            got
        };
        let server = adtb_wire::cert::end_point(&der(&served.certs.server));
        let bound = tls(&server.expect("the server's binding data"));
        assert_eq!(
            Kind::Ready,
            bound.answer.kind,
            "bound to the server's certificate"
        );
        let elsewhere = tls(&[0; 32]);
        assert!(auth_failed(&elsewhere.answer), "bound to another channel");
        served.stop(&rt);
    });
    assert_eq!(Outcome::Finished, outcome);
}

/// The BLAKE3-256 hash of no bytes: the `args` of ad hoc text with no parameter it hashes.
const NO_ARGS: &str = "0xaf1349b9f5f9a1a6a0404dea36dcc9499bcb25c9adc112b7cc9a93cae41f3262";

#[test]
fn a_password_set_by_text_over_a_session_proves_the_role_and_stays_out_of_its_call_row() {
    let outcome = Sim::new(11, adtb_sim::Config::default()).run(|rt| {
        let served = Served::start(&rt);
        let db = served.db.get();
        (db.role_authority())
            .grant_capability("web", adtb::Capability::Schema, false)
            .expect("the capability");
        let web = |password: &str| client::Options {
            auth: auth(SCRAM, Some(password)),
            wait: WAIT,
            ..client::Options::peer("web", None)
        };
        let mut c = client::Client::connect(&rt, &served.unix, &web(PASSWORD))
            .expect("web proves its password");
        let p = Param {
            name: "p".into(),
            ty: Type::Text,
            value: Value::Text("quill".into()),
        };
        let set = c.call_text("alter role web password p", vec![p], CallOptions::default());
        assert_eq!(0, set.expect("the password is set").results.len());
        c.goodbye().expect("the connection ends");
        let failed = Refused {
            reason: Refusal::AuthFailed,
            message: String::new(),
        };
        let old = client::Client::connect(&rt, &served.unix, &web(PASSWORD)).map(drop);
        assert_eq!(
            Err(client::Error::Handshake(failed)),
            old,
            "the old password"
        );
        let new = client::Client::connect(&rt, &served.unix, &web("quill"));
        new.expect("the new password proves web")
            .goodbye()
            .expect("the connection ends");
        let grants = "from a in catalog::audit.Grant where a.role == \"web\" select a.statement";
        let grants = adtb_simkit::api::query(db, grants);
        assert_eq!(vec!["\"alter role web password\"".to_owned()], grants);
        let calls = "from a in catalog::audit.Call where a.role == \"web\" select a.args";
        let calls = adtb_simkit::api::query(db, calls);
        assert_eq!(
            vec![NO_ARGS.to_owned()],
            calls,
            "the password is not hashed"
        );
        served.stop(&rt);
    });
    assert_eq!(Outcome::Finished, outcome);
}
