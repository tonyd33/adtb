//! Serve a database file on Unix sockets and TCP with TLS until SIGTERM or SIGINT.

use std::io::{self, Write};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use adtb::runtime::{Addr, IoError};
use adtb::{Database, Log, OpenOptions, OpenSetting, Registration};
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

/// How a server opens its file.
#[derive(Clone, Debug, clap::Args)]
pub(crate) struct Opening {
    #[arg(long, value_name = "SIZE", help = "the buffer pool's size")]
    pool: Option<String>,
    #[arg(
        long = "bundle",
        value_name = "FILE",
        help = "deploy the bundle file FILE at open, as a program gives it"
    )]
    bundles: Vec<PathBuf>,
    #[arg(
        long = "option",
        value_name = "NAME=VALUE",
        help = "open with the setting NAME, as sys::process_options names and shows it"
    )]
    options: Vec<String>,
    #[cfg(feature = "testing")]
    #[arg(
        long,
        help = "do no work but what a client asks for, and close no connection for being slow"
    )]
    only_asked: bool,
}

/// Longer than any test serves.
#[cfg(feature = "testing")]
const UNREACHED: Duration = Duration::from_secs(24 * 3600);

impl Opening {
    /// Returns the settings of the listener `name`, which with `only_asked` waits for its peers
    /// past any limit.
    fn listener(&self, name: &str) -> Settings {
        let settings = Settings {
            name: Arc::from(name),
            ..Settings::default()
        };
        #[cfg(feature = "testing")]
        if self.only_asked {
            return Settings {
                handshake: UNREACHED,
                linger: UNREACHED,
                ..settings
            };
        }
        settings
    }
}

/// Returns the open options `opening` states, or why one is refused: a name `--option` does not
/// take, a name given twice, `--pool` with `pool_bytes`, and a value the setting does not take.
fn open_options(opening: &Opening) -> Result<OpenOptions, String> {
    let mut options = OpenOptions {
        pool_bytes: opening.pool.as_deref().map(size).transpose()?,
        #[cfg(feature = "testing")]
        testing: if opening.only_asked {
            adtb::testing::Knobs::without_own_work()
        } else {
            adtb::testing::Knobs::default()
        },
        ..OpenOptions::default()
    };
    let mut given: Vec<OpenSetting> = opening
        .pool
        .as_ref()
        .map(|_| OpenSetting::PoolBytes)
        .into_iter()
        .collect();
    for option in &opening.options {
        let Some((name, value)) = option.split_once('=') else {
            return Err(format!("--option {option}: no `NAME=VALUE`"));
        };
        let refused = |why: &str| format!("--option {option}: {why}");
        let Some(setting) = OpenSetting::named(name).filter(|s| s.takes_text()) else {
            let taken: Vec<&str> = (OpenSetting::ALL.iter())
                .filter(|s| s.takes_text())
                .map(|s| s.name())
                .collect();
            return Err(refused(&format!(
                "`{name}` is no open setting --option takes; it takes {}",
                taken.join(", ")
            )));
        };
        if given.contains(&setting) {
            return Err(refused(&format!("`{name}` is given twice")));
        }
        given.push(setting);
        setting.give(&mut options, value).map_err(|e| refused(&e))?;
    }
    Ok(options)
}

/// Open the database `file` as `opening` states, serve it on `listeners`, printing the address of
/// each on a line, until SIGTERM or SIGINT, then shut the server down and close the file. Returns
/// true, or why it could not serve.
pub(crate) fn served(
    file: &Path,
    opening: &Opening,
    listeners: Listeners<'_>,
) -> Result<bool, String> {
    if listeners.unix.is_empty() && listeners.tcp.is_empty() {
        return Err("serve needs a listener: --unix PATH or --tcp ADDRESS".to_owned());
    }
    let tls = listeners.tls.load(!listeners.tcp.is_empty())?;
    let mut options = open_options(opening)?;
    for path in &opening.bundles {
        let refused = |e: String| format!("--bundle {}: {e}", path.display());
        let text = std::fs::read_to_string(path).map_err(|e| refused(e.to_string()))?;
        (options.registrations)
            .push(Registration::bundle(text).map_err(|e| refused(e.to_string()))?);
    }
    let stops = Stops::block().map_err(|e| format!("SIGTERM and SIGINT do not block: {e}"))?;
    let db = adtb::open(file, &Log::default(), &options)
        .map_err(|e| format!("{}: {e}", file.display()))?;
    let server = match listen(&db, file, (opening, listeners), tls) {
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
    (opening, listeners): (&Opening, Listeners<'_>),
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
        match server.listen(Endpoint::Unix(absolute), opening.listener("local")) {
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
        match server.listen(Endpoint::Tcp(*addr, tls.clone()), opening.listener("tcp")) {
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
