//! `adtb serve` run as a child process, the shell connected to it, and a list-append workload
//! against it under SIGKILL, SIGSTOP and SIGCONT.

extern crate adtb_lang as _;

mod served;
mod workload;

use std::process::Output;

use adtb::runtime::Addr;
use adtb_client::{Client, Error, Options, Password};
use adtb_sys::os::{Backend, OsRuntime};
use adtb_testkit::certs::{Cert, Profile, always, pem};
use adtb_testkit::scratch::Scratch;
use adtb_wire::wire::Refusal;
use adtb_wire::wire::{CallOptions, LEAST_CREDIT, Param, Type, Value};
use rustls::pki_types::CertificateDer;

use served::{Served, arg, create, shell, shell_with};

const SCHEMA: &str = r"module test
add module test
add type User = { id: Key users, name: Text }
add relation users : User key id generate sequence
add type Identity { id: Key identities, user: Key users }
  = EmailPass { email: Text, hash: Bytes }
  | Google    { gid: Text }
  | Apple     { sub: Text }
add relation identities : Identity
  key id generate sequence
  unique (email) in EmailPass
  unique (gid) in Google
  unique (sub) in Apple
";

const SEED: &str = r#"transact
  let ann = insert users { name: "ann" }
  let bo = insert users { name: "bo" }
  insert identities.EmailPass { user: key ann, email: "ann@example.com", hash: bytes("h1") }
  insert identities.Google { user: key ann, gid: "g-ann" }
  insert identities.Apple { user: key bo, sub: "a-bo" }
"#;

fn lines(bytes: &[u8]) -> Vec<String> {
    (String::from_utf8(bytes.to_vec())
        .expect("UTF-8 output")
        .lines())
    .map(str::to_owned)
    .collect()
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8(bytes.to_vec()).expect("UTF-8 output")
}

/// Returns the output of the shell connected to `addr` as `role`, reading the script `stdin`.
fn remote(addr: &str, role: &str, stdin: &str) -> Output {
    shell(&[addr, "--role", role], stdin)
}

/// Returns a scratch directory and the path of the database file in it, created from
/// [`SCHEMA`] and seeded.
fn seeded(label: &str) -> (Scratch, std::path::PathBuf) {
    let dir = Scratch::short(label);
    let db = dir.join("db.adt");
    create(&db, SCHEMA, SEED);
    (dir, db)
}

#[test]
fn the_shell_runs_texts_and_transactions_through_a_served_unix_socket() {
    let (dir, db) = seeded("serve-shell");
    let sock = dir.socket("db.sock");
    let served = Served::start(&db, &["--unix", arg(&sock)], 1, &dir.join("serve.err"))
        .unwrap_or_else(|(status, err)| panic!("adtb serve exits {status}: {err}"));
    assert_eq!(vec![format!("adt://{}", sock.display())], served.addrs);
    let addr = served.addrs[0].clone();
    let script = r#"from i in identities select match i
  | EmailPass e -> e.email
  | Google g    -> "google " ++ g.gid
  | Apple a     -> "apple " ++ a.sub
from u in users select { name: u.name, id: u.id } order by u.name
\begin
insert users { name: "cy" }
insert users { name: 1 }
from u in users select u.name order by u.name
\commit
\begin
insert users { name: "di" }
\rollback
transact
  let ed = insert users { name: "ed" }
  insert identities.Google { user: key ed, gid: "g-ed" }

\begin
insert users { name: "fay" }
"#;
    let out = remote(&addr, "owner", script);
    assert_eq!(Some(1), out.status.code(), "{out:?}");
    let mut sign_ins = lines(&out.stdout);
    let rest = sign_ins.split_off(3);
    sign_ins.sort();
    assert_eq!(
        vec![
            r#""ann@example.com""#,
            r#""apple a-bo""#,
            r#""google g-ann""#
        ],
        sign_ins
    );
    assert_eq!(
        vec![
            r#"{ name: "ann", id: users.key(1) }"#,
            r#"{ name: "bo", id: users.key(2) }"#,
            r#""ann""#,
            r#""bo""#,
            r#""cy""#,
        ],
        rest
    );
    assert_eq!(
        concat!(
            "Rejected { reason: Invalid { detail: \"expected Text, found I64\" } }\n",
            "the open transaction is rolled back\n",
        ),
        text(&out.stderr)
    );
    let out = remote(
        &addr,
        "owner",
        "from u in users select u.name order by u.name\n",
    );
    assert_eq!(
        (
            Some(0),
            [r#""ann""#, r#""bo""#, r#""cy""#, r#""ed""#]
                .map(String::from)
                .to_vec()
        ),
        (out.status.code(), lines(&out.stdout)),
        "{out:?}"
    );
    let (status, err) = served.stop(libc::SIGTERM);
    assert_eq!((Some(0), String::new()), (status.code(), err));
    let out = shell(
        &[arg(&db), "-c", "from i in identities.Google select i.gid"],
        "",
    );
    let mut gids = lines(&out.stdout);
    gids.sort();
    assert_eq!(vec![r#""g-ann""#, r#""g-ed""#], gids, "{out:?}");
}

/// Contract: a client granting the least credit, and back only what it receives, gets a row larger
/// than it whole from a served database.
#[test]
fn a_row_larger_than_the_least_credit_reaches_the_client_whole() {
    let (dir, db) = seeded("serve-credit");
    let sock = dir.socket("db.sock");
    let served = Served::start(&db, &["--unix", arg(&sock)], 1, &dir.join("serve.err"))
        .unwrap_or_else(|(s, err)| panic!("adtb serve exits {s}: {err}"));
    let rt = OsRuntime::new(dir.path(), Backend::Pool { threads: 2 });
    let options = Options {
        credit: LEAST_CREDIT,
        ..Options::peer("owner", None)
    };
    let mut c = Client::connect(&rt, &Addr::Unix(sock), &options).expect("the client connects");
    for length in [16_379, 16_380, 200_000] {
        let long = "x".repeat(length);
        let p = Param {
            name: "p".into(),
            ty: Type::Text,
            value: Value::Text(long.clone()),
        };
        let reply = c.call_text("from x in [1] select p", vec![p], CallOptions::default());
        let reply = reply.unwrap_or_else(|e| panic!("a row of {length}: {e}"));
        let rows = reply.results[0].elements(&Type::Text).expect("texts");
        assert!(
            matches!(&rows[..], [Value::Text(t)] if *t == long),
            "a row of {length} is whole"
        );
    }
    c.goodbye().expect("the server closes");
    let (status, err) = served.stop(libc::SIGTERM);
    assert!(status.success(), "adtb serve exits {status}: {err}");
}

#[test]
fn a_role_no_peer_mapping_names_is_refused_and_sigint_stops_the_server() {
    let (dir, db) = seeded("serve-role");
    let sock = dir.socket("db.sock");
    let served = Served::start(&db, &["--unix", arg(&sock)], 1, &dir.join("serve.err"))
        .unwrap_or_else(|(status, err)| panic!("adtb serve exits {status}: {err}"));
    let out = remote(&served.addrs[0], "web", "from u in users select u.name\n");
    assert_eq!(
        (
            Some(1),
            format!(
                "{}: the server refused the connection: AuthFailed\n",
                served.addrs[0]
            )
        ),
        (out.status.code(), text(&out.stderr)),
        "{out:?}"
    );
    let (status, err) = served.stop(libc::SIGINT);
    assert_eq!((Some(0), String::new()), (status.code(), err));
}

#[test]
fn a_second_server_of_one_file_and_a_busy_socket_are_refused() {
    let (dir, db) = seeded("serve-twice");
    let sock = dir.socket("db.sock");
    let served = Served::start(&db, &["--unix", arg(&sock)], 1, &dir.join("serve.err"))
        .unwrap_or_else(|(status, err)| panic!("adtb serve exits {status}: {err}"));
    let other = dir.socket("other.sock");
    let Err((status, err)) = Served::start(&db, &["--unix", arg(&other)], 1, &dir.join("2.err"))
    else {
        panic!("a second server of the file listens");
    };
    assert_eq!(
        (
            Some(2),
            format!("{}: the file is locked by another process\n", db.display())
        ),
        (status.code(), err)
    );
    let second = dir.join("second.adt");
    create(&second, SCHEMA, "");
    let Err((status, err)) = Served::start(&second, &["--unix", arg(&sock)], 1, &dir.join("3.err"))
    else {
        panic!("a second server listens on a busy socket");
    };
    assert_eq!(
        (
            Some(2),
            format!("--unix {}: the address is in use\n", sock.display())
        ),
        (status.code(), err)
    );
    let (status, err) = served.stop(libc::SIGTERM);
    assert_eq!((Some(0), String::new()), (status.code(), err));
}

/// Every open setting a text gives, given by `--option` as `sys::process_options` shows it,
/// shows as given with that value.
#[test]
fn every_option_opens_with_the_setting_it_names_and_a_bad_one_stops_the_server() {
    let (dir, db) = seeded("serve-option");
    let sock = dir.socket("db.sock");
    let archive = dir.join("archive");
    std::fs::create_dir(&archive).expect("the archive directory is made");
    let given = [
        ("pool_bytes", "67108864"),
        ("query_memory_bytes", "12345678"),
        ("per_query_memory_bytes", "1234567"),
        ("workers", "3"),
        ("file_root", "data"),
        ("file_roots", "in, more"),
        ("export_roots", "out, dumps"),
        ("log_archive", arg(&archive)),
    ];
    let texted: Vec<&str> = (adtb::OpenSetting::ALL.iter())
        .filter(|s| s.takes_text())
        .map(|s| s.name())
        .collect();
    assert_eq!(texted, given.map(|(name, _)| name));
    let mut args: Vec<String> = Vec::new();
    for (name, value) in given {
        args.extend(["--option".to_owned(), format!("{name}={value}")]);
    }
    args.extend(["--unix".to_owned(), arg(&sock).to_owned()]);
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let served = Served::start(&db, &args, 1, &dir.join("serve.err"))
        .unwrap_or_else(|(status, err)| panic!("adtb serve exits {status}: {err}"));
    let shown = r#"from o in sys::process_options select o.name ++ "=" ++ o.value ++ (if o.derived then " derived" else "")
"#;
    let out = remote(&served.addrs[0], "owner", shown);
    let got = lines(&out.stdout);
    for (name, value) in given {
        let want = format!("{:?}", format!("{name}={value}"));
        assert!(got.contains(&want), "{want} in {got:?}, {out:?}");
    }
    assert_eq!(Some(0), out.status.code(), "{out:?}");
    let (status, err) = served.stop(libc::SIGTERM);
    assert_eq!((Some(0), String::new()), (status.code(), err));
    let taken = "it takes pool_bytes, query_memory_bytes, per_query_memory_bytes, workers, \
                 file_root, file_roots, export_roots, log_archive";
    let refusals: [(&[&str], String); 8] = [
        (
            &["--option", "colour=red"],
            format!("--option colour=red: `colour` is no open setting --option takes; {taken}"),
        ),
        (
            &["--option", "fix_rounds=3"],
            format!(
                "--option fix_rounds=3: `fix_rounds` is no open setting --option takes; {taken}"
            ),
        ),
        (
            &["--option", "file_root="],
            "--option file_root=: an empty path is no root".to_owned(),
        ),
        (
            &["--option", "export_roots=out, "],
            "--option export_roots=out, : an empty path is no root".to_owned(),
        ),
        (
            &["--option", "workers=2", "--option", "workers=3"],
            "--option workers=3: `workers` is given twice".to_owned(),
        ),
        (
            &["--pool", "64MiB", "--option", "pool_bytes=67108864"],
            "--option pool_bytes=67108864: `pool_bytes` is given twice".to_owned(),
        ),
        (
            &["--option", "query_memory_bytes=1GiB"],
            "--option query_memory_bytes=1GiB: `1GiB` is no whole number of bytes".to_owned(),
        ),
        (
            &["--option", "workers=0"],
            "--option workers=0: `0` is no number of workers above 0".to_owned(),
        ),
    ];
    for (i, (refused, why)) in refusals.into_iter().enumerate() {
        let mut args = refused.to_vec();
        args.extend(["--unix", arg(&sock)]);
        let Err((status, err)) = Served::start(&db, &args, 1, &dir.join(format!("{i}.err"))) else {
            panic!("adtb serve {args:?} listens");
        };
        assert_eq!(
            (Some(2), format!("{why}\n")),
            (status.code(), err),
            "{args:?}"
        );
    }
}

/// The binary as shipped takes no switch that holds the engine's own work.
#[test]
fn the_shipped_server_refuses_to_do_only_what_a_client_asks_for() {
    let (dir, db) = seeded("serve-only-asked");
    let sock = dir.socket("db.sock");
    let args = ["--only-asked", "--unix", arg(&sock)];
    let Err((status, err)) = Served::start(&db, &args, 1, &dir.join("serve.err")) else {
        panic!("adtb serve {args:?} listens");
    };
    assert_eq!(
        (
            Some(2),
            Some("error: unexpected argument '--only-asked' found")
        ),
        (status.code(), err.lines().next())
    );
}

/// The owner's password, set in process before serving.
const PASSWORD: &str = "pencil";

/// Returns the authority of a run, written as the PEM file `ca.pem` in `dir`, and the arguments
/// serving TLS with a certificate for 127.0.0.1 it issued, written as PEM files in `dir`.
fn tls_files(dir: &Scratch) -> (Cert, Vec<String>) {
    let (not_before, not_after) = always();
    let ca = Cert::authority("adtb test authority");
    let server = ca.issue(&Profile {
        subject: &[("CN", "db.test")],
        server: Some("127.0.0.1"),
        not_before,
        not_after,
    });
    let (cert, key) = (dir.join("cert.pem"), dir.join("key.pem"));
    std::fs::write(&cert, pem("CERTIFICATE", &server.der)).expect("the certificate is written");
    std::fs::write(&key, pem("PRIVATE KEY", &server.key)).expect("the key is written");
    let authority = pem("CERTIFICATE", &ca.der);
    std::fs::write(dir.join("ca.pem"), authority).expect("the authority is written");
    let args = ["--tls-cert", arg(&cert), "--tls-key", arg(&key)];
    (ca, args.map(str::to_owned).to_vec())
}

#[test]
fn a_tls_listener_serves_scram_with_channel_binding_to_a_client_and_the_shell_and_refuses_peer() {
    let (dir, db) = seeded("serve-tcp");
    let opened = adtb::open(&db, &adtb::Log::default(), &adtb::OpenOptions::default())
        .expect("the file opens");
    (opened.role_authority().set_password("owner", PASSWORD)).expect("the password is set");
    opened.close().expect("the file closes");
    let sock = dir.socket("db.sock");
    let (ca, tls) = tls_files(&dir);
    let mut args = vec!["--tcp", "127.0.0.1:0", "--unix", arg(&sock)];
    args.extend(tls.iter().map(String::as_str));
    let served = Served::start(&db, &args, 2, &dir.join("serve.err"))
        .unwrap_or_else(|(status, err)| panic!("adtb serve exits {status}: {err}"));
    let [unix, tcp] = served.addrs.as_slice() else {
        panic!("one address per listener: {:?}", served.addrs)
    };
    assert_eq!(&format!("adt://{}", sock.display()), unix);
    let port = tcp
        .strip_prefix("adt://127.0.0.1:")
        .expect("a loopback TCP address");
    let port: u16 = port.parse().expect("a port");
    assert_ne!(0, port);
    let rt = OsRuntime::new(dir.path(), Backend::Pool { threads: 1 });
    let addr = Addr::Tcp(std::net::SocketAddr::from(([127, 0, 0, 1], port)));
    let roots = [CertificateDer::from(ca.der)];
    let tls = adtb_client::Tls::new(&roots, "127.0.0.1", None).expect("the client's TLS loads");
    let peer = Options {
        tls: Some(tls),
        ..Options::peer("owner", None)
    };
    match Client::connect(&rt, &addr, &peer) {
        Err(Error::Handshake(r)) => assert_eq!(Refusal::AuthFailed, r.reason),
        other => panic!("a peer Hello over TCP is refused, got {other:?}"),
    }
    let scram = Options {
        mechanism: "SCRAM-SHA-256-PLUS".to_owned(),
        password: Some(Password(PASSWORD.to_owned())),
        ..peer
    };
    let mut client = Client::connect(&rt, &addr, &scram).expect("SCRAM over TLS is Ready");
    let query = "from u in users select u.name order by u.name";
    let reply = (client.call_text(query, Vec::new(), CallOptions::default())).expect("it reads");
    let names: Vec<Value> = (reply.results.iter())
        .flat_map(|r| r.elements(&Type::Text).expect("the rows read"))
        .collect();
    assert_eq!(
        vec![Value::Text("ann".into()), Value::Text("bo".into())],
        names
    );
    client.goodbye().expect("it says goodbye");
    let query = "from u in users select u.name order by u.name\n";
    let out = remote(unix, "owner", query);
    assert_eq!(vec![r#""ann""#, r#""bo""#], lines(&out.stdout), "{out:?}");
    shell_over_tls(&dir, tcp, query);
    let (status, err) = served.stop(libc::SIGTERM);
    assert_eq!((Some(0), String::new()), (status.code(), err));
}

/// What a run of the shell ends with: its exit status, the lines it wrote to stdout and its
/// stderr.
type Ended = (Option<i32>, Vec<String>, String);

/// Check the shell at `tcp`, a TLS listener serving [`tls_files`], running `query`: SCRAM bound
/// to the TLS session with the password `--password-file` or else the environment gives, none
/// written to its output.
fn shell_over_tls(dir: &Scratch, tcp: &str, query: &str) {
    let ca = dir.join("ca.pem");
    let (right, wrong) = (dir.join("right"), dir.join("wrong"));
    std::fs::write(&right, format!("{PASSWORD}\n")).expect("the password file is written");
    std::fs::write(&wrong, "quill\n").expect("the password file is written");
    let (ca, right, wrong) = (arg(&ca), arg(&right), arg(&wrong));
    let names = [r#""ann""#, r#""bo""#].map(String::from).to_vec();
    let read: Ended = (Some(0), names, String::new());
    let refused = format!("{tcp}: the server refused the connection: AuthFailed\n");
    let refused: Ended = (Some(1), Vec::new(), refused);
    let untrusting = format!(
        "{tcp}: a TCP address needs --tls-ca FILE, the authorities trusted to issue the server's \
         certificate\n"
    );
    let cases: [(&[&str], Option<&str>, Ended); 5] = [
        (&["--tls-ca", ca], Some(PASSWORD), read.clone()),
        (&["--tls-ca", ca, "--password-file", right], None, read),
        (
            &["--tls-ca", ca, "--password-file", wrong],
            Some(PASSWORD),
            refused.clone(),
        ),
        (&["--tls-ca", ca], Some("quill"), refused),
        (&[], Some(PASSWORD), (Some(1), Vec::new(), untrusting)),
    ];
    for (i, (args, password, want)) in cases.into_iter().enumerate() {
        let mut all = vec![tcp, "--role", "owner"];
        all.extend(args);
        let out = shell_with(&all, password, query);
        let got = (out.status.code(), lines(&out.stdout), text(&out.stderr));
        assert_eq!(want, got, "case {i}");
        for shown in [&out.stdout, &out.stderr] {
            let shown = text(shown);
            let secret = shown.contains(PASSWORD) || shown.contains("quill");
            assert!(!secret, "case {i} writes no password");
        }
    }
}
