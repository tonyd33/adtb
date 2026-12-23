//! Serve a database file on Unix sockets and TCP with TLS until SIGTERM or SIGINT.

use std::io::{self, Write};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use adtb::runtime::{Addr, IoError};
use adtb::{Database, Log, OpenOptions, Registration};
use adtb_server::{Config, Endpoint, Server, Settings, Tls, Wire};
use adtb_sys::os::{OsRuntime, Stops};

/// How long a shutdown keeps sending the replies of calls still running.
const DRAIN: Duration = Duration::from_secs(5);

/// The listeners a server opens: Unix socket paths, and TCP addresses with their TLS.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Listeners<'a> {
    pub(crate) unix: &'a [PathBuf],
    pub(crate) tcp: &'a [SocketAddr],
    pub(crate) tls: TlsFiles<'a>,
}

/// The PEM files of a TCP listener's TLS.
#[derive(Clone, Copy, Debug)]
pub(crate) struct TlsFiles<'a> {
    pub(crate) cert: Option<&'a Path>,
    pub(crate) key: Option<&'a Path>,
    pub(crate) client_ca: Option<&'a Path>,
}

impl TlsFiles<'_> {
    /// Returns the TLS the files state, `None` when they name none, or why they state none a
    /// TCP listener serves.
    fn load(&self, tcp: bool) -> Result<Option<Tls>, String> {
        let read = |flag: &str, path: &Path| {
            std::fs::read(path).map_err(|e| format!("{flag} {}: {e}", path.display()))
        };
        match (tcp, self.cert, self.key) {
            (false, None, None) if self.client_ca.is_none() => Ok(None),
            (false, ..) => Err(
                "--tls-cert, --tls-key and --tls-client-ca serve only a --tcp listener".to_owned(),
            ),
            (true, Some(cert), Some(key)) => {
                let clients = match self.client_ca {
                    Some(path) => read("--tls-client-ca", path)?,
                    None => Vec::new(),
                };
                let (chain, key_pem) = (read("--tls-cert", cert)?, read("--tls-key", key)?);
                Tls::from_pem(&chain, &key_pem, &clients).map(Some)
            }
            (true, cert, _) => Err(format!(
                "--tcp needs TLS: {} not given",
                if cert.is_none() {
                    "--tls-cert"
                } else {
                    "--tls-key"
                }
            )),
        }
    }
}

/// How a server opens its file: the buffer pool's size, the bundle files it deploys and each
/// `NAME=VALUE` of `--option`.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Opening<'a> {
    pub(crate) pool: Option<&'a str>,
    pub(crate) bundles: &'a [PathBuf],
    pub(crate) options: &'a [String],
}

/// The open settings `--option` takes, by the name `sys::process_options` shows.
const OPTIONS: [&str; 7] = [
    "pool_bytes",
    "query_memory_bytes",
    "per_query_memory_bytes",
    "workers",
    "file_root",
    "file_roots",
    "log_archive",
];

/// Returns the open options `opening` states, or why one is refused: a name `--option` does not
/// take, a name given twice, `--pool` with `pool_bytes`, and a value that does not parse.
fn open_options(opening: &Opening<'_>) -> Result<OpenOptions, String> {
    let mut options = OpenOptions {
        pool_bytes: opening.pool.map(size).transpose()?,
        ..OpenOptions::default()
    };
    let mut given: Vec<&str> = opening.pool.map(|_| "pool_bytes").into_iter().collect();
    for option in opening.options {
        let Some((name, value)) = option.split_once('=') else {
            return Err(format!("--option {option}: no `NAME=VALUE`"));
        };
        let refused = |why: &str| format!("--option {option}: {why}");
        if !OPTIONS.contains(&name) {
            return Err(refused(&format!(
                "no open setting `{name}`; --option takes {}",
                OPTIONS.join(", ")
            )));
        }
        if given.contains(&name) {
            return Err(refused(&format!("`{name}` is given twice")));
        }
        given.push(name);
        let number = || {
            value
                .parse::<u64>()
                .map_err(|_| refused(&format!("`{value}` is no whole number of bytes")))
        };
        match name {
            "pool_bytes" => options.pool_bytes = Some(number()?),
            "query_memory_bytes" => {
                options.query_memory = options.query_memory.with_budget(Some(number()?));
            }
            "per_query_memory_bytes" => {
                options.query_memory = options.query_memory.with_per_query(Some(number()?));
            }
            "workers" => {
                let n = value.parse::<usize>().ok().filter(|n| *n > 0);
                options.workers = Some(n.ok_or_else(|| {
                    refused(&format!("`{value}` is no number of workers above 0"))
                })?);
            }
            "file_root" => options.file_root = Some(PathBuf::from(value)),
            "file_roots" => {
                options.file_roots = (value.split(", "))
                    .filter(|p| !p.is_empty())
                    .map(PathBuf::from)
                    .collect();
            }
            _ => options.log_archive = (!value.is_empty()).then(|| PathBuf::from(value)),
        }
    }
    Ok(options)
}

/// Open the database `file` as `opening` states, serve it on `listeners`, printing the address of
/// each on a line, until SIGTERM or SIGINT, then shut the server down and close the file. Returns
/// true, or why it could not serve.
pub(crate) fn served(
    file: &Path,
    opening: Opening<'_>,
    listeners: Listeners<'_>,
) -> Result<bool, String> {
    if listeners.unix.is_empty() && listeners.tcp.is_empty() {
        return Err("serve needs a listener: --unix PATH or --tcp ADDRESS".to_owned());
    }
    let tls = listeners.tls.load(!listeners.tcp.is_empty())?;
    let mut options = open_options(&opening)?;
    for path in opening.bundles {
        let refused = |e: String| format!("--bundle {}: {e}", path.display());
        let text = std::fs::read_to_string(path).map_err(|e| refused(e.to_string()))?;
        (options.registrations)
            .push(Registration::bundle(text).map_err(|e| refused(e.to_string()))?);
    }
    let stops = Stops::block().map_err(|e| format!("SIGTERM and SIGINT do not block: {e}"))?;
    let db = adtb::open(file, &Log::default(), &options)
        .map_err(|e| format!("{}: {e}", file.display()))?;
    let server = match listen(&db, file, listeners, tls) {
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
    tls: Option<Tls>,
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
        match server.listen(Endpoint::Unix(absolute), settings) {
            Ok(Addr::Unix(at)) => writeln!(out, "listening on adt://{}", at.display()),
            Ok(Addr::Tcp(at)) => panic!("a Unix socket listens at the TCP address {at}"),
            Err(e) => return Err(format!("{flag}: {}", refused(e))),
        }
        .map_err(|e| format!("stdout: {e}"))?;
    }
    for addr in listeners.tcp {
        let Some(tls) = &tls else {
            return Err("--tcp needs TLS: --tls-cert and --tls-key".to_owned());
        };
        let settings = Settings {
            name: Arc::from("tcp"),
            ..Settings::default()
        };
        match server.listen(Endpoint::Tcp(*addr, tls.clone()), settings) {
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
