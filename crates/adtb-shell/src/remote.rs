//! Run texts on a server through one connection, as a role it maps the shell's OS user to or
//! whose password the shell proves.

use std::io;
use std::net::ToSocketAddrs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use adtb::runtime::Addr;
use adtb_client::{Auth, Client, Error, Options, Password, Tls};
use adtb_sys::os::{Backend as Io, OsRuntime};
use adtb_wire::scram::Failure;
use adtb_wire::wire::{Begin, CallOptions, Commit};

use crate::printed::printed;
use crate::session::Backend;

/// What starts the address of a server.
const SCHEME: &str = "adt://";

/// The port of a TCP address that names none.
const PORT: u16 = 7433;

/// The environment variable holding the password a server's address is connected with.
pub(crate) const PASSWORD_VAR: &str = "ADTB_PASSWORD";

/// How long the shell waits for a server's next bytes.
const WAIT: Duration = Duration::from_secs(24 * 3600);

/// A server's address.
#[derive(Debug)]
pub(crate) enum Address {
    /// A Unix socket at an absolute path.
    Unix(PathBuf),
    /// A TCP host, a DNS name or an IP address, its port and the database it names, empty for
    /// the listener's default.
    Tcp {
        host: String,
        port: u16,
        database: String,
    },
}

/// Returns the address `file` names when it is a server's, `adt:///PATH` or
/// `adt://HOST[:PORT][/DATABASE]`, or which part of it is wrong, quoting none of it, since a
/// password can stand in any; `None` when `file` is a database file.
pub(crate) fn address(file: &Path) -> Option<Result<Address, String>> {
    let rest = file.to_str()?.strip_prefix(SCHEME)?;
    if rest.starts_with('/') {
        return Some(Ok(Address::Unix(PathBuf::from(rest))));
    }
    let (authority, database) = rest.split_once('/').unwrap_or((rest, ""));
    let tcp = host_port(authority).map(|(host, port)| Address::Tcp {
        host: host.to_owned(),
        port,
        database: database.to_owned(),
    });
    Some(tcp.map_err(|why| format!("the server's address: {why}")))
}

/// Returns the host and port `authority` names, `HOST`, `HOST:PORT`, `[V6]` or `[V6]:PORT`, the
/// port [`PORT`] when it names none.
fn host_port(authority: &str) -> Result<(&str, u16), String> {
    let (host, port) = match authority.strip_prefix('[') {
        Some(v6) => match v6.split_once(']') {
            Some((host, "")) => (host, None),
            Some((host, rest)) => match rest.strip_prefix(':') {
                Some(port) => (host, Some(port)),
                None => return Err("only a port follows an IPv6 host".to_owned()),
            },
            None => return Err("an IPv6 host ends with ]".to_owned()),
        },
        None => match authority.split_once(':') {
            Some((host, port)) => (host, Some(port)),
            None => (authority, None),
        },
    };
    if host.is_empty() {
        return Err("the address names no host".to_owned());
    }
    let port = match port {
        Some(p) => p
            .parse()
            .map_err(|_| "the port is no number from 0 to 65535".to_owned())?,
        None => PORT,
    };
    Ok((host, port))
}

/// How the shell proves its role: a password, and the PEM certificates of the authorities it
/// trusts to issue a TCP server's certificate.
pub(crate) struct Proof<'a> {
    pub(crate) password: Option<&'a str>,
    pub(crate) roots: Option<&'a [u8]>,
}

/// A connection to a server and the interactive transaction a `\begin` opened through it.
pub(crate) struct Remote {
    client: Client<OsRuntime>,
    txn: Option<u64>,
}

impl Remote {
    /// Connect to the server at `address` as `role`: on a Unix socket by SCRAM when `proof`
    /// holds a password and by peer authentication otherwise, over TCP by SCRAM bound to a TLS
    /// session with a server whose certificate for the host an authority of `proof` issued,
    /// trying each address the host resolves to in turn. Returns the connection, or why it was
    /// not made.
    pub(crate) fn connect(
        address: &Address,
        role: &str,
        proof: &Proof<'_>,
    ) -> Result<Remote, String> {
        let dir = std::env::current_dir().map_err(|e| e.to_string())?;
        let rt = OsRuntime::new(dir, Io::Pool { threads: 1 });
        let mut options = Options {
            client_name: format!("adtb {}", env!("CARGO_PKG_VERSION")),
            wait: WAIT,
            ..Options::peer(role, None)
        };
        let (host, port) = match address {
            Address::Unix(path) => {
                if proof.roots.is_some() {
                    return Err("--tls-ca trusts a server only over TCP".to_owned());
                }
                if let Some(p) = proof.password {
                    options.auth = Auth::Scram(Password(p.to_owned()));
                }
                let at = Addr::Unix(path.clone());
                let client = Client::connect(&rt, &at, &options).map_err(|e| failure(&e))?;
                return Ok(Remote { client, txn: None });
            }
            Address::Tcp {
                host,
                port,
                database,
            } => {
                database.clone_into(&mut options.database);
                (host, *port)
            }
        };
        let roots = proof.roots.ok_or(
            "a TCP address needs --tls-ca FILE, the authorities trusted to issue the server's \
             certificate",
        )?;
        let password = proof.password.ok_or_else(|| {
            format!("a TCP address needs a password: --password-file PATH or {PASSWORD_VAR}")
        })?;
        options.auth = Auth::ScramPlus(Password(password.to_owned()));
        options.tls = Some(Tls::from_pem(roots, host).map_err(|e| format!("--tls-ca: {e}"))?);
        let resolved = (host.as_str(), port).to_socket_addrs();
        let resolved = resolved.map_err(|e| format!("the host does not resolve: {e}"))?;
        let mut last = "the host resolves to no address".to_owned();
        for addr in resolved {
            match Client::connect(&rt, &Addr::Tcp(addr), &options) {
                Ok(client) => return Ok(Remote { client, txn: None }),
                Err(e @ (Error::Io(_) | Error::Unwritten(_))) => last = failure(&e),
                Err(e) => return Err(failure(&e)),
            }
        }
        Err(last)
    }

    /// End the connection with Goodbye.
    pub(crate) fn close(self) {
        if self.client.goodbye().is_err() {
            // The connection already ended, the server having closed it.
        }
    }
}

impl Backend for Remote {
    fn run(
        &mut self,
        text: &str,
        line: &mut dyn FnMut(&str) -> io::Result<()>,
    ) -> io::Result<Result<(), String>> {
        let options = CallOptions {
            txn: self.txn,
            ..CallOptions::default()
        };
        let reply = match self.client.call_text(text, Vec::new(), options) {
            Ok(reply) => reply,
            Err(e) => return Ok(Err(failure(&e))),
        };
        for result in &reply.results {
            let ty = match result.described() {
                Some(Ok(described)) => described.ty,
                Some(Err(e)) => return Ok(Err(format!("a result's type does not read: {e}"))),
                None => return Ok(Err("a result of the text has no type".to_owned())),
            };
            let rows = match result.elements(&ty) {
                Ok(rows) => rows,
                Err(e) => return Ok(Err(format!("a result's rows do not read: {e}"))),
            };
            for row in &rows {
                match printed(&ty, row) {
                    Ok(text) => line(&text)?,
                    Err(e) => return Ok(Err(e)),
                }
            }
        }
        Ok(Ok(()))
    }

    fn open(&self) -> bool {
        self.txn.is_some()
    }

    fn begin(&mut self) -> Result<(), String> {
        let begun = self.client.begin(&Begin::default());
        self.txn = Some(begun.map_err(|e| failure(&e))?);
        Ok(())
    }

    fn commit(&mut self) -> Result<(), String> {
        let commit = Commit {
            txn: self.txn.take().expect("a transaction is open to commit"),
            request: None,
            durability: None,
        };
        self.client
            .commit(&commit)
            .map(drop)
            .map_err(|e| failure(&e))
    }

    fn rollback(&mut self) -> Result<(), String> {
        let txn = self.txn.take().expect("a transaction is open to roll back");
        self.client.rollback(txn).map(drop).map_err(|e| failure(&e))
    }
}

/// Returns what the shell prints for `e`: a server's error as its value of the prelude sum
/// `Error`.
fn failure(e: &Error) -> String {
    match e {
        Error::Server(f) => adtb::Error::print_encoded(&f.value).unwrap_or_else(|why| why),
        Error::Ended(f) => {
            let why = adtb::Error::print_encoded(&f.value).unwrap_or_else(|why| why);
            format!("the server ended the connection: {why}")
        }
        Error::Handshake(r) if r.message.is_empty() => {
            format!("the server refused the connection: {:?}", r.reason)
        }
        Error::Handshake(r) => {
            format!(
                "the server refused the connection: {:?}: {}",
                r.reason, r.message
            )
        }
        Error::Closed => "the server closed the connection".to_owned(),
        Error::Tls(why) => format!("the connection's TLS failed: {why}"),
        Error::Scram(Failure::Iterations) => {
            "the server asks for an iteration count outside 4096 to 1000000".to_owned()
        }
        Error::Scram(why) => format!("the server did not prove the password: {why:?}"),
        Error::Plaintext => "a password mechanism over TCP needs TLS".to_owned(),
        Error::Unbindable => {
            "the server's certificate names no hash its channel binding can use".to_owned()
        }
        Error::TimedOut => "the server did not answer".to_owned(),
        Error::Io(e) | Error::Unwritten(e) => format!("the connection failed: {e:?}"),
        Error::Unencoded(e) => format!("the request has no encoding: {e}"),
        Error::Malformed(e) => format!("the server's reply is malformed: {e}"),
        Error::Unexpected { stream, kind } => {
            format!("the server sent {kind:?} on stream {stream}, which does not take it")
        }
        Error::Unsettled { cause, .. } => failure(cause),
    }
}
