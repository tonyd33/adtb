//! Run texts on a server through one connection, as a role it maps the shell's OS user to.

use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

use adtb::runtime::Addr;
use adtb_client::{Client, Error, Options};
use adtb_sys::os::{Backend as Io, OsRuntime};
use adtb_wire::scram::Failure;
use adtb_wire::wire::{Begin, CallOptions, Commit};

use crate::printed::printed;
use crate::session::Backend;

/// What starts the address of a server's Unix socket, before the socket's absolute path.
const SCHEME: &str = "adt://";

/// How long the shell waits for a server's next bytes.
const WAIT: Duration = Duration::from_secs(24 * 3600);

/// Returns the address `file` names when it is a server's, `adt:///PATH`, or why it names none
/// the shell connects to; `None` when `file` is a database file.
pub(crate) fn address(file: &Path) -> Option<Result<Addr, String>> {
    let rest = file.to_str()?.strip_prefix(SCHEME)?;
    if !rest.starts_with('/') {
        return Some(Err(format!(
            "{}: the shell connects only to a Unix socket, adt:///PATH",
            file.display()
        )));
    }
    Some(Ok(Addr::Unix(PathBuf::from(rest))))
}

/// A connection to a server and the interactive transaction a `\begin` opened through it.
pub(crate) struct Remote {
    client: Client<OsRuntime>,
    txn: Option<u64>,
}

impl Remote {
    /// Connect to the server at `addr` as `role` by peer authentication. Returns the connection,
    /// or why it was not made.
    pub(crate) fn connect(addr: &Addr, role: &str) -> Result<Remote, String> {
        let dir = std::env::current_dir().map_err(|e| e.to_string())?;
        let rt = OsRuntime::new(dir, Io::Pool { threads: 1 });
        let options = Options {
            client_name: format!("adtb {}", env!("CARGO_PKG_VERSION")),
            wait: WAIT,
            ..Options::peer(role, None)
        };
        let client = Client::connect(&rt, addr, &options).map_err(|e| failure(&e))?;
        Ok(Remote { client, txn: None })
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
        Error::NoPassword => "a password mechanism needs a password".to_owned(),
        Error::Plaintext => "a password mechanism over TCP needs TLS".to_owned(),
        Error::Unbindable => {
            "the server's certificate names no hash its channel binding can use".to_owned()
        }
        Error::TimedOut => "the server did not answer".to_owned(),
        Error::Io(e) => format!("the connection failed: {e:?}"),
        Error::Malformed(e) => format!("the server's reply is malformed: {e}"),
        Error::Unexpected { stream, kind } => {
            format!("the server sent {kind:?} on stream {stream}, which does not take it")
        }
    }
}
