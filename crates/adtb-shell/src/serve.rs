//! Serve a database file on Unix sockets and loopback TCP until SIGTERM or SIGINT.

use std::io::{self, Write};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use adtb::runtime::{Addr, IoError};
use adtb::{Database, Log, OpenOptions};
use adtb_server::{Config, Server, Settings, Wire};
use adtb_sys::os::{OsRuntime, Stops};

/// How long a shutdown keeps sending the replies of calls still running.
const DRAIN: Duration = Duration::from_secs(5);

/// The listeners a server opens: Unix socket paths and TCP addresses.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Listeners<'a> {
    pub(crate) unix: &'a [PathBuf],
    pub(crate) tcp: &'a [SocketAddr],
}

/// Open the database `file` with a buffer pool of `pool` bytes when given, serve it on
/// `listeners`, printing the address of each on a line, until SIGTERM or SIGINT, then shut the
/// server down and close the file. Returns true, or why it could not serve.
pub(crate) fn served(
    file: &Path,
    pool: Option<&str>,
    listeners: Listeners<'_>,
) -> Result<bool, String> {
    if let Some(a) = listeners.tcp.iter().find(|a| !a.ip().is_loopback()) {
        return Err(format!(
            "--tcp {a}: only a loopback address is served, since TCP has no TLS yet"
        ));
    }
    let options = OpenOptions {
        pool_bytes: pool.map(size).transpose()?,
        ..OpenOptions::default()
    };
    let stops = Stops::block().map_err(|e| format!("SIGTERM and SIGINT do not block: {e}"))?;
    let db = adtb::open(file, &Log::default(), &options)
        .map_err(|e| format!("{}: {e}", file.display()))?;
    let server = match listen(&db, file, listeners) {
        Ok(server) => server,
        Err(why) => {
            if let Err(e) = db.close() {
                return Err(format!("{why}\n{}: {e}", file.display()));
            }
            return Err(why);
        }
    };
    let stopped = stops.wait();
    server.shutdown(DRAIN);
    drop(server);
    db.close().map_err(|e| format!("{}: {e}", file.display()))?;
    stopped.map_err(|e| format!("waiting for SIGTERM or SIGINT failed: {e}"))?;
    Ok(true)
}

/// Returns a server of `db`, opened from `file`, listening on each of `listeners` and having
/// printed each one's address, or why one does not listen.
fn listen(
    db: &Database,
    file: &Path,
    listeners: Listeners<'_>,
) -> Result<Server<OsRuntime>, String> {
    let sched = db
        .scheduler()
        .map_err(|e| format!("{}: {e}", file.display()))?;
    let config = Arc::new(Config {
        db: db.clone(),
        database: (file.file_stem())
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_default(),
        release: format!("adtb {}", env!("CARGO_PKG_VERSION")),
        max_frame: 1 << 16,
        max_streams: 256,
        max_message: 1 << 24,
    });
    let server = Server::new(sched.runtime().clone(), sched, move || {
        Box::new(Wire::new(config.clone()))
    });
    let mut out = io::stdout();
    for path in listeners.unix {
        let flag = format!("--unix {}", path.display());
        let absolute = std::path::absolute(path).map_err(|e| format!("{flag}: {e}"))?;
        let settings = Settings {
            name: Arc::from("local"),
            ..Settings::default()
        };
        match server.listen(Addr::Unix(absolute), settings) {
            Ok(Addr::Unix(at)) => writeln!(out, "listening on adt://{}", at.display()),
            Ok(Addr::Tcp(at)) => panic!("a Unix socket listens at the TCP address {at}"),
            Err(e) => return Err(format!("{flag}: {}", refused(e))),
        }
        .map_err(|e| format!("stdout: {e}"))?;
    }
    for addr in listeners.tcp {
        let settings = Settings {
            name: Arc::from("tcp"),
            ..Settings::default()
        };
        match server.listen(Addr::Tcp(*addr), settings) {
            Ok(Addr::Tcp(at)) => writeln!(out, "listening on adt://{at}"),
            Ok(Addr::Unix(at)) => panic!("a TCP listener listens at the path {}", at.display()),
            Err(e) => return Err(format!("--tcp {addr}: {}", refused(e))),
        }
        .map_err(|e| format!("stdout: {e}"))?;
    }
    out.flush().map_err(|e| format!("stdout: {e}"))?;
    Ok(server)
}

/// Returns why a listener does not listen, from the error of its `Listen`.
fn refused(e: IoError) -> String {
    match e {
        IoError::Exists => "the address is in use".to_owned(),
        e => format!("the address does not listen: {e:?}"),
    }
}

/// Returns the bytes `text` states: a whole number, alone or followed by `B`, `KiB`, `MiB`,
/// `GiB` or `TiB`.
fn size(text: &str) -> Result<u64, String> {
    let digits = text.len() - text.trim_start_matches(|c: char| c.is_ascii_digit()).len();
    let (number, unit) = text.split_at(digits);
    let shift = match unit {
        "" | "B" => 0,
        "KiB" => 10,
        "MiB" => 20,
        "GiB" => 30,
        "TiB" => 40,
        _ => return Err(format!("--pool {text}: not a size such as 512MiB or 8GiB")),
    };
    (number.parse::<u64>().ok())
        .and_then(|n| n.checked_mul(1 << shift))
        .ok_or_else(|| format!("--pool {text}: not a size such as 512MiB or 8GiB"))
}
