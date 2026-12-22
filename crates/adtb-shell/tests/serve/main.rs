//! `adtb serve` run as a child process, the shell connected to it, and a list-append workload
//! against it under SIGKILL, SIGSTOP and SIGCONT.

extern crate adtb_lang as _;

mod served;
mod workload;

use std::process::Output;

use adtb::runtime::Addr;
use adtb_client::{Client, Error, Options};
use adtb_sys::os::{Backend, OsRuntime};
use adtb_testkit::scratch::Scratch;
use adtb_wire::wire::Refusal;

use served::{Served, arg, create, shell};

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

#[test]
fn a_loopback_tcp_listener_serves_the_protocol_and_refuses_peer_authentication() {
    let (dir, db) = seeded("serve-tcp");
    let sock = dir.socket("db.sock");
    let args = ["--tcp", "127.0.0.1:0", "--unix", arg(&sock)];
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
    match Client::connect(&rt, &addr, &Options::peer("owner", None)) {
        Err(Error::Handshake(r)) => assert_eq!(Refusal::AuthFailed, r.reason),
        other => panic!("a peer Hello over TCP is refused, got {other:?}"),
    }
    let out = remote(tcp, "owner", "from u in users select u.name\n");
    assert_eq!(
        (
            Some(1),
            format!("{tcp}: the shell connects only to a Unix socket, adt:///PATH\n")
        ),
        (out.status.code(), text(&out.stderr))
    );
    let query = "from u in users select u.name order by u.name\n";
    let out = remote(unix, "owner", query);
    assert_eq!(vec![r#""ann""#, r#""bo""#], lines(&out.stdout), "{out:?}");
    let (status, err) = served.stop(libc::SIGTERM);
    assert_eq!((Some(0), String::new()), (status.code(), err));
}
