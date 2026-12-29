//! Run the `adtb` shell: parse its flags, open or create the file and read texts.

#[cfg(any(test, feature = "testing"))]
extern crate adtb_heap_cap as _;

mod describe;
mod ledger;
mod printed;
mod remote;
mod schema;
mod serve;
mod session;
mod text;

use std::io::{self, BufRead, IsTerminal, Read, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use adtb::{ArchiveTarget, CallOptions, CreateOptions, Log, OpenOptions, Proof, RestorePoint};
use adtb_lang::lex::decode_text;
use adtb_lang::textual::{Form, print};
use adtb_lang::types::{Base, Ty};
use clap::{Parser, Subcommand};
use zeroize::Zeroizing;

use session::{Backend, Command, Local, Session};
use text::Shape;

const PROMPT: &str = "adtb> ";
const CONTINUE: &str = "  ... ";

#[derive(Debug, Parser)]
#[command(
    name = "adtb",
    args_conflicts_with_subcommands = true,
    subcommand_negates_reqs = true,
    about = "Open the database FILE, or connect to the server whose address FILE is, and run \
             ad hoc text against it: TEXT when -c gives one, else the texts read from stdin, \
             with a prompt on a terminal.",
    after_help = "At the prompt, \\help lists the shell's commands.",
    args_override_self = true
)]
struct Args {
    #[command(subcommand)]
    tool: Option<Tool>,
    #[arg(
        value_name = "FILE",
        required = true,
        help = "the database file, or adt:///PATH for a server's Unix socket at PATH"
    )]
    file: Option<PathBuf>,
    #[arg(long, help = "create FILE when it does not exist")]
    create: bool,
    #[command(flatten)]
    log: LogFiles,
    #[arg(
        short = 'c',
        value_name = "TEXT",
        allow_hyphen_values = true,
        help = "run TEXT and exit"
    )]
    text: Option<String>,
    #[arg(
        long,
        value_name = "ROLE",
        help = "the role to connect as when FILE is a server's address"
    )]
    role: Option<String>,
    #[arg(
        long = "tls-ca",
        value_name = "FILE",
        help = "the PEM certificates of the authorities trusted to issue the certificate of the \
                server whose TCP address FILE is"
    )]
    tls_ca: Option<PathBuf>,
    #[arg(
        long = "password-file",
        value_name = "PATH",
        help = "prove the role's password, the one the file PATH holds, or standard input to its \
                end when PATH is -, less one trailing line feed; without it, the one \
                ADTB_PASSWORD holds"
    )]
    password_file: Option<PathBuf>,
}

#[derive(Debug, clap::Args)]
struct DatabaseFile {
    #[arg(value_name = "FILE", help = "the database file")]
    path: PathBuf,
}

#[derive(Debug, clap::Args)]
struct LogFiles {
    #[arg(
        long = "schema",
        value_name = "FILE",
        allow_hyphen_values = true,
        help = "the next migration of the database's log; the first may instead be a schema \
                file of declarations"
    )]
    paths: Vec<PathBuf>,
}

#[derive(Debug, Subcommand)]
enum Tool {
    /// Hold FILE, check it whole and print a row per finding, failing when there is one. A damaged
    /// copy of the file's header, page 0 or 1, may be one a crash left half written, which verify
    /// cannot tell from one damaged since. Every open but that of `ledger verify` writes both
    /// copies anew, so only the first after the damage finds it.
    Verify {
        #[command(flatten)]
        file: DatabaseFile,
        #[command(flatten)]
        log: LogFiles,
    },
    /// Copy the database FILE to the empty directory TARGET.
    Backup {
        #[command(flatten)]
        file: DatabaseFile,
        #[arg(value_name = "TARGET", help = "the backup directory")]
        target: PathBuf,
        #[arg(long, help = "then prove the backup by a test restore")]
        verify: bool,
        #[arg(
            long,
            help = "add a link to the chain of backups in TARGET, copying only the pages changed \
                    since its last link's start"
        )]
        incremental: bool,
        #[command(flatten)]
        log: LogFiles,
    },
    /// Write a logical dump of the database FILE to the empty directory TARGET.
    Dump {
        #[command(flatten)]
        file: DatabaseFile,
        #[arg(value_name = "TARGET", help = "the dump directory")]
        target: PathBuf,
        #[arg(
            long = "encrypt-with",
            value_name = "PATH",
            help = "encrypt under the passphrase the file PATH holds, or standard input to its \
                    end when PATH is -, less one trailing line feed"
        )]
        encrypt_with: Option<PathBuf>,
        #[command(flatten)]
        log: LogFiles,
    },
    /// Write a new database file PATH from the backup or dump at SOURCE.
    Restore {
        #[arg(value_name = "SOURCE", help = "the backup or dump directory")]
        source: PathBuf,
        #[arg(value_name = "PATH", help = "the new database file")]
        path: PathBuf,
        #[arg(
            long = "decrypt-with",
            value_name = "PATH",
            help = "decrypt a dump under the passphrase the file PATH holds, or standard input \
                    to its end when PATH is -, less one trailing line feed"
        )]
        decrypt_with: Option<PathBuf>,
        #[arg(
            long = "to-position",
            value_name = "EPOCH/LSN@HISTORY",
            help = "restore to this position"
        )]
        to_position: Option<String>,
        #[arg(
            long = "to-time",
            value_name = "INSTANT",
            help = "restore to this instant"
        )]
        to_time: Option<String>,
        #[arg(
            long = "before-version",
            value_name = "N",
            help = "restore to before this version"
        )]
        before_version: Option<u64>,
        #[arg(
            long = "archive",
            value_name = "DIR",
            help = "the log archive a restore past the backup's end replays"
        )]
        archive: Option<PathBuf>,
    },
    /// Write every row of the database FILE, with its catalog, into the new database file PATH.
    Compact {
        #[command(flatten)]
        file: DatabaseFile,
        #[arg(
            long = "into",
            value_name = "PATH",
            required = true,
            help = "the new database file, on the file system of FILE"
        )]
        into: PathBuf,
    },
    /// Print the plan of TEXT, a query, a write or a registered call, on the database FILE.
    Explain {
        #[command(flatten)]
        file: DatabaseFile,
        #[arg(
            value_name = "TEXT",
            allow_hyphen_values = true,
            help = "what to explain"
        )]
        text: String,
    },
    /// Finalize the upgrade of the database FILE to this release's format.
    Upgrade {
        #[command(flatten)]
        file: DatabaseFile,
        #[arg(
            long,
            required = true,
            help = "finalize the upgrade; it cannot be undone"
        )]
        finalize: bool,
    },
    /// Serve the database FILE to clients until SIGTERM or SIGINT.
    Serve {
        #[command(flatten)]
        file: DatabaseFile,
        #[command(flatten)]
        opening: serve::Opening,
        #[arg(
            long,
            value_name = "PATH",
            help = "listen on a Unix socket at PATH, as the listener `local`"
        )]
        unix: Vec<PathBuf>,
        #[arg(
            long,
            value_name = "ADDRESS",
            help = "listen on TCP with TLS at ADDRESS, as the listener `tcp`"
        )]
        tcp: Vec<std::net::SocketAddr>,
        #[arg(
            long,
            value_name = "FILE",
            help = "the PEM certificate chain a TCP listener serves"
        )]
        tls_cert: Option<PathBuf>,
        #[arg(long, value_name = "FILE", help = "the PEM key of --tls-cert")]
        tls_key: Option<PathBuf>,
        #[arg(
            long,
            value_name = "FILE",
            help = "the PEM authorities whose client certificates a TCP listener trusts"
        )]
        tls_client_ca: Option<PathBuf>,
    },
    /// Register the bundle file BUNDLE with the database FILE.
    Register {
        #[command(flatten)]
        file: DatabaseFile,
        #[arg(value_name = "BUNDLE", help = "the bundle file")]
        bundle: PathBuf,
    },
    /// Apply the migration files MIGRATION to the database FILE, in order.
    Migrate {
        #[command(flatten)]
        file: DatabaseFile,
        #[arg(value_name = "MIGRATION", required = true, help = "a migration file")]
        migrations: Vec<PathBuf>,
    },
    /// Write the descriptor a client generator reads: of the bundle file BUNDLE checked over the
    /// migration log of DIR, or with --edition of an edition alone.
    Describe(describe::Args),
    /// Export or verify the head digest of the ledger of `catalog::audit`.
    #[command(subcommand)]
    Ledger(ledger::Tool),
    /// Archive a prefix of `catalog::audit`.
    #[command(subcommand)]
    Audit(AuditTool),
}

#[derive(Debug, Subcommand)]
enum AuditTool {
    /// Archive the rows of `catalog::audit` of the database FILE through N to the new file PATH,
    /// with the ledger blocks they empty, then remove them.
    Archive {
        #[command(flatten)]
        file: DatabaseFile,
        #[arg(
            long,
            value_name = "N",
            allow_hyphen_values = true,
            help = "the last sequence number archived"
        )]
        through: i64,
        #[arg(long = "to", value_name = "PATH", help = "the new archive file")]
        to: PathBuf,
    },
}

/// Run `tool` and return whether it succeeded, or why it could not run.
fn run_tool(tool: &Tool) -> Result<bool, String> {
    match tool {
        Tool::Verify {
            file: DatabaseFile { path: file },
            log: LogFiles { paths },
        } if file.is_dir() => proved(file, paths),
        Tool::Verify {
            file: DatabaseFile { path: file },
            log: LogFiles { paths },
        } => verified(file, paths),
        Tool::Backup {
            file: DatabaseFile { path: file },
            target,
            verify,
            incremental,
            log: LogFiles { paths },
        } => backed_up(file, target, *verify, *incremental, paths),
        Tool::Dump {
            file: DatabaseFile { path: file },
            target,
            encrypt_with,
            log: LogFiles { paths },
        } => quoted_path(target).and_then(|to| {
            let key = passphrase("--encrypt-with", encrypt_with.as_deref())?;
            let key = key.as_deref().map(String::as_str);
            written(file, &to, key, "", "dump", paths)
        }),
        Tool::Restore {
            source,
            path,
            decrypt_with,
            to_position,
            to_time,
            before_version,
            archive,
        } => passphrase("--decrypt-with", decrypt_with.as_deref()).and_then(|key| {
            let key = key.map(|mut k| adtb::Passphrase::new(std::mem::take(&mut *k)));
            restored(
                source,
                key.as_ref(),
                path,
                to_position.as_deref(),
                to_time.as_deref(),
                *before_version,
                archive.clone(),
            )
        }),
        Tool::Compact {
            file: DatabaseFile { path: file },
            into,
        } => compacted(file, into),
        Tool::Explain {
            file: DatabaseFile { path: file },
            text,
        } => ran(file, &format!("explain {text}")),
        Tool::Upgrade {
            file: DatabaseFile { path: file },
            ..
        } => ran(file, "finalize upgrade"),
        Tool::Serve {
            file: DatabaseFile { path: file },
            opening,
            unix,
            tcp,
            tls_cert,
            tls_key,
            tls_client_ca,
        } => {
            let tls = serve::TlsFiles {
                cert: tls_cert.as_deref(),
                key: tls_key.as_deref(),
                client_ca: tls_client_ca.as_deref(),
            };
            let listeners = serve::Listeners { unix, tcp, tls };
            serve::served(file, opening, listeners)
        }
        Tool::Register {
            file: DatabaseFile { path: file },
            bundle,
        } => quoted(std::slice::from_ref(bundle))
            .and_then(|path| ran(file, &format!("register bundle {path}"))),
        Tool::Migrate {
            file: DatabaseFile { path: file },
            migrations,
        } => quoted(migrations).and_then(|files| ran(file, &format!("apply migrations {files}"))),
        Tool::Describe(args) => describe::described(args),
        Tool::Ledger(tool) => ledger::run(tool),
        Tool::Audit(AuditTool::Archive {
            file: DatabaseFile { path: file },
            through,
            to,
        }) => quoted(std::slice::from_ref(to))
            .and_then(|path| ran(file, &format!("archive audit through {through} to {path}"))),
    }
}

fn main() -> ExitCode {
    adtb_sys::panics::quiet_fatal_io();
    let args = Args::parse();
    if let Some(tool) = &args.tool {
        let done = run_tool(tool);
        return match done {
            Ok(true) => ExitCode::SUCCESS,
            Ok(false) => ExitCode::FAILURE,
            Err(why) => {
                report(&why);
                ExitCode::from(2)
            }
        };
    }
    if let Err(why) = flags_agree(&args) {
        report(&why);
        return ExitCode::from(2);
    }
    match shell(&args) {
        Ok(true) => ExitCode::SUCCESS,
        Ok(false) => ExitCode::FAILURE,
        Err(why) => {
            report(&why);
            ExitCode::FAILURE
        }
    }
}

fn report(message: &str) {
    if let Err(e) = writeln!(io::stderr(), "{message}") {
        panic!("stderr accepts the report {message:?}: {e}");
    }
}

/// Returns why the flags of `args` do not go together: a server's address needs `--role` and
/// takes no `--create` or `--schema`, and a file takes no `--role`, `--tls-ca` or
/// `--password-file`.
fn flags_agree(args: &Args) -> Result<(), String> {
    let address = args.file.as_deref().and_then(remote::address).is_some();
    match (address, &args.role) {
        (false, _) if args.tls_ca.is_some() || args.password_file.is_some() => {
            Err("--tls-ca and --password-file take a server's address".to_owned())
        }
        (true, _) if args.create || !args.log.paths.is_empty() => {
            Err("--create and --schema take a database file, not a server's address".to_owned())
        }
        (true, None) => Err("a server's address needs --role, the role to connect as".to_owned()),
        (false, Some(_)) => Err("--role names a role only with a server's address".to_owned()),
        _ => Ok(()),
    }
}

/// Open the database `args` names, or connect to the server it names, and run its text, its
/// script or its session. Returns whether every text succeeded, or why the shell could not run.
fn shell(args: &Args) -> Result<bool, String> {
    let file = args.file.as_ref().ok_or("no FILE")?;
    if let Some(at) = remote::address(file) {
        let role = args.role.as_deref().expect("an address comes with a role");
        let at = at?;
        let password = match passphrase("--password-file", args.password_file.as_deref())? {
            Some(password) => Some(password),
            None => password_var()?,
        };
        let read = |path: &Path| {
            std::fs::read(path).map_err(|e| format!("--tls-ca {}: {e}", path.display()))
        };
        let roots = args.tls_ca.as_deref().map(read).transpose()?;
        let proof = remote::Proof {
            password: password.as_deref().map(String::as_str),
            roots: roots.as_deref(),
        };
        let backend = remote::Remote::connect(&at, role, &proof)
            .map_err(|e| format!("connecting to the server: {e}"))?;
        let mut session = Session::new(backend, io::stdout(), io::stderr());
        let ok = session_ran(&mut session, args.text.as_deref())?;
        session.into_backend().close();
        return Ok(ok);
    }
    let log = log(&args.log.paths)?;
    let options = OpenOptions {
        create: args.create.then(CreateOptions::default),
        ..reading(args.text.as_deref().is_some_and(text::retires))
    };
    let db = adtb::open(file, &log, &options).map_err(|e| format!("{}: {e}", file.display()))?;
    let mut session = Session::new(Local::new(&db), io::stdout(), io::stderr());
    let ok = session_ran(&mut session, args.text.as_deref())?;
    drop(session);
    db.close().map_err(|e| e.to_string())?;
    Ok(ok)
}

/// Run `text`, or the texts read from stdin when `None`, then roll back a transaction left
/// open. Returns whether every text succeeded, or at a prompt true, or why reading or writing
/// failed.
fn session_ran<B: Backend>(
    session: &mut Session<B, io::Stdout, io::Stderr>,
    text: Option<&str>,
) -> Result<bool, String> {
    let interactive = text.is_none() && io::stdin().is_terminal();
    let ran = match text {
        Some(text) => session.run(text),
        None => read(session, io::stdin().lock(), interactive),
    };
    ran.and_then(|()| session.finish())
        .map_err(|e| e.to_string())?;
    Ok(!session.failed() || interactive)
}

/// Write the database `file` into the new database file `into`. Returns true, or why it could not
/// run.
fn compacted(file: &Path, into: &Path) -> Result<bool, String> {
    adtb::compact(file, into, &OpenOptions::default())
        .map_err(|e| format!("{}: {e}", file.display()))?;
    Ok(true)
}

/// Open the database `file` and run `text` on it as `-c` does. Returns whether it succeeded, or
/// why the file could not be opened.
fn ran(file: &Path, text: &str) -> Result<bool, String> {
    let failed = |e: &dyn std::fmt::Display| format!("{}: {e}", file.display());
    let db = adtb::open(file, &Log::default(), &OpenOptions::default()).map_err(|e| failed(&e))?;
    let mut session = Session::new(Local::new(&db), io::stdout(), io::stderr());
    session.run(text).map_err(|e| failed(&e))?;
    let ok = !session.failed();
    drop(session);
    db.close().map_err(|e| failed(&e))?;
    Ok(ok)
}

/// Returns `path` absolute, as a quoted string of the language.
///
/// Returns an error when the language has no text for the path: it is not UTF-8, or its literal
/// reads back as another path.
fn quoted_path(path: &Path) -> Result<String, String> {
    let absolute = std::path::absolute(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let text = absolute
        .to_str()
        .ok_or_else(|| format!("{}: the path is not UTF-8", path.display()))?;
    let literal =
        print(&adtb::Value::text(text), &Form::Base(Base::Text)).map_err(|e| e.to_string())?;
    if decode_text(&literal) != text {
        return Err(format!(
            "{}: the path is not in Unicode NFC, the form a text of the language is read in",
            absolute.display()
        ));
    }
    Ok(literal)
}

/// Returns each of `paths` absolute, as a quoted string of the language, separated by spaces.
fn quoted(paths: &[PathBuf]) -> Result<String, String> {
    let out: Result<Vec<_>, _> = paths.iter().map(|p| quoted_path(p)).collect();
    Ok(out?.join(" "))
}

/// Returns the options of an open that writes no row of the schema, over a constraint this build
/// does not admit when `reads_unadmitted`.
fn reading(reads_unadmitted: bool) -> OpenOptions {
    OpenOptions {
        reads_unadmitted,
        ..OpenOptions::default()
    }
}

/// Check the database `file` while holding it and print each finding. Returns whether it has
/// none, or why the check could not run.
fn verified(file: &Path, paths: &[PathBuf]) -> Result<bool, String> {
    let failed = |e: &dyn std::fmt::Display| format!("{}: {e}", file.display());
    let log = log(paths)?;
    let rows = adtb::verify_file(file, &log, &reading(true)).map_err(|e| failed(&e))?;
    let form = rows.form().clone();
    let mut clean = true;
    let mut out = io::stdout();
    for row in rows {
        let v = row.map_err(|e| failed(&e))?;
        let line = print(&v, &form).map_err(|e| failed(&e))?;
        writeln!(out, "{line}").map_err(|e| failed(&e))?;
        clean = false;
    }
    Ok(clean)
}

/// Copy the database `file` to `target`, then prove the copy when `verify`. Returns whether it is
/// proven or unasked to be, or why it could not run.
fn backed_up(
    file: &Path,
    target: &Path,
    verify: bool,
    incremental: bool,
    paths: &[PathBuf],
) -> Result<bool, String> {
    let to = quoted_path(target)?;
    let tail = if incremental { " incremental" } else { "" };
    written(file, &to, None, tail, "backup", paths)?;
    if verify {
        return proved(target, paths);
    }
    Ok(true)
}

/// Run the command `command to TO`, `to` a path [`quoted_path`] printed, followed by `tail` on the
/// database `file`, encrypting under `key` when given. Returns true, or why it could not run.
fn written(
    file: &Path,
    to: &str,
    key: Option<&str>,
    tail: &str,
    command: &str,
    paths: &[PathBuf],
) -> Result<bool, String> {
    let failed = |e: &dyn std::fmt::Display| format!("{}: {e}", file.display());
    let log = log(paths)?;
    let db = adtb::open(file, &log, &reading(command == "dump")).map_err(|e| failed(&e))?;
    let mut text = format!("{command} to {to}{tail}");
    let params: Vec<_> = key
        .map(|k| ("k", Ty::Base(Base::Text), adtb::Value::text(k)))
        .into_iter()
        .collect();
    if key.is_some() {
        text.push_str(" encrypt k");
    }
    db.query_text(&text, &params, &CallOptions::default())
        .map_err(|e| failed(&e))?;
    for (constraint, why) in db.unadmitted().map_err(|e| failed(&e))? {
        writeln!(
            io::stderr(),
            "{}: constraint {constraint} is not admitted: {why}; a restore refuses this {command} until a migration drops the constraint, or restates it once the rows are mended",
            file.display()
        )
        .map_err(|e| failed(&e))?;
    }
    db.close().map_err(|e| failed(&e))?;
    Ok(true)
}

/// Write the new database `path` from the backup or dump at `source`, a dump decrypted under
/// `key` when given, up to `position` as `EPOCH/LSN@HISTORY`, an
/// instant if `timed`, or `before` a version, and print where the restore through `log_archive`
/// ended and the pages its manifest lists as copied damaged. Returns true, or why it could not run.
fn restored(
    source: &Path,
    key: Option<&adtb::Passphrase>,
    path: &Path,
    position: Option<&str>,
    time: Option<&str>,
    before: Option<u64>,
    log_archive: Option<PathBuf>,
) -> Result<bool, String> {
    let failed = |e: &dyn std::fmt::Display| format!("{}: {e}", source.display());
    let archive = ArchiveTarget::path(source).map_err(|e| failed(&e))?;
    let to = match (position, time, before) {
        (Some(position), _, _) => RestorePoint::Position(position_of(position)?),
        (None, Some(time), _) => RestorePoint::Instant(instant_of(time)?),
        (None, None, Some(version)) => RestorePoint::Version(version),
        (None, None, None) => RestorePoint::Latest,
    };
    let archived = log_archive.is_some();
    let options = OpenOptions {
        log_archive,
        ..OpenOptions::default()
    };
    let restored =
        adtb::restore_decrypted(&archive, path, to, options, key).map_err(|e| failed(&e))?;
    let mut out = io::stdout();
    if let Some((end, at)) = restored.reached.filter(|_| archived) {
        let at = jiff::Timestamp::from_microsecond(at).map_err(|e| failed(&e))?;
        writeln!(out, "restored to position {end}, at {at}").map_err(|e| failed(&e))?;
    }
    for page in restored.damaged {
        writeln!(out, "page {page} was copied damaged").map_err(|e| failed(&e))?;
    }
    Ok(true)
}

/// Returns the passphrase the file `path` holds, or standard input to its end when `path` is `-`,
/// less one trailing line feed; none without `path`; or why it could not be read, naming `flag`.
///
/// Postconditions:
/// - The buffer it returns is zeroed when dropped.
fn passphrase(flag: &str, path: Option<&Path>) -> Result<Option<Zeroizing<String>>, String> {
    let Some(path) = path else {
        return Ok(None);
    };
    let failed = |e: &dyn std::fmt::Display| format!("{flag} {}: {e}", path.display());
    let mut bytes = Zeroizing::new(Vec::new());
    let read = match path.to_str() {
        Some("-") => io::stdin().lock().read_to_end(&mut bytes).map(drop),
        _ => std::fs::read(path).map(|b| *bytes = b),
    };
    read.map_err(|e| failed(&e))?;
    let mut text = match String::from_utf8(std::mem::take(&mut *bytes)) {
        Ok(text) => Zeroizing::new(text),
        Err(e) => {
            drop(Zeroizing::new(e.into_bytes()));
            return Err(failed(&"the passphrase is not UTF-8 text"));
        }
    };
    if text.ends_with('\n') {
        text.pop();
    }
    if text.is_empty() {
        return Err(failed(&"the passphrase is empty"));
    }
    Ok(Some(text))
}

/// Returns the password the environment variable [`remote::PASSWORD_VAR`] holds, none when it is
/// unset, or why it holds none.
///
/// Postconditions:
/// - The buffer it returns is zeroed when dropped.
fn password_var() -> Result<Option<Zeroizing<String>>, String> {
    match std::env::var(remote::PASSWORD_VAR) {
        Ok(text) if text.is_empty() => Err(format!("{} is empty", remote::PASSWORD_VAR)),
        Ok(text) => Ok(Some(Zeroizing::new(text))),
        Err(std::env::VarError::NotPresent) => Ok(None),
        Err(std::env::VarError::NotUnicode(_)) => {
            Err(format!("{} is not UTF-8 text", remote::PASSWORD_VAR))
        }
    }
}

/// Returns the instant that the RFC 3339 `text` writes, in microseconds since the Unix epoch.
fn instant_of(text: &str) -> Result<i64, String> {
    let at: jiff::Timestamp = text.parse().map_err(|e| format!("--to-time {text}: {e}"))?;
    Ok(at.as_microsecond())
}

/// Returns the position that `EPOCH/LSN@HISTORY` writes.
fn position_of(text: &str) -> Result<adtb::Position, String> {
    (text.parse()).map_err(|e| format!("--to-position {text}: {e}"))
}

/// Prove the backup at `dir` by a test restore and print what keeps it from being proven. Returns
/// whether it is proven, or why the test could not run.
fn proved(dir: &Path, paths: &[PathBuf]) -> Result<bool, String> {
    let failed = |e: &dyn std::fmt::Display| format!("{}: {e}", dir.display());
    let log = log(paths)?;
    let archive = ArchiveTarget::path(dir).map_err(|e| failed(&e))?;
    let proof = adtb::prove(&archive, &log, &OpenOptions::default()).map_err(|e| failed(&e))?;
    let mut out = io::stdout();
    match proof {
        Proof::Proven => Ok(true),
        Proof::Failed(found) => {
            for line in found {
                writeln!(out, "{line}").map_err(|e| failed(&e))?;
            }
            Ok(false)
        }
        Proof::Unproven { function } => {
            let function = function.unwrap_or_default();
            writeln!(out, "unproven: needs host function {function}").map_err(|e| failed(&e))?;
            Ok(false)
        }
    }
}

/// Returns the log of the migration files at `paths`, the first of which may be a schema file.
fn log(paths: &[PathBuf]) -> Result<Log, String> {
    let mut texts = Vec::with_capacity(paths.len());
    for (i, path) in paths.iter().enumerate() {
        let in_file = |e: &dyn std::fmt::Display| format!("{}: {e}", path.display());
        let text = std::fs::read_to_string(path).map_err(|e| in_file(&e))?;
        texts.push(match i {
            0 => schema::first_migration(&text).map_err(|e| {
                let lines: Vec<String> = e.lines().map(|l| in_file(&l)).collect();
                lines.join("\n")
            })?,
            _ => text,
        });
    }
    Ok(Log::new(texts))
}

/// Read `input` a line at a time, running each text and each command, prompting on stdout
/// when `interactive`.
fn read<B: Backend, O: Write, E: Write>(
    session: &mut Session<B, O, E>,
    input: impl BufRead,
    interactive: bool,
) -> io::Result<()> {
    let mut pending = String::new();
    let mut lines = input.lines().peekable();
    loop {
        if interactive {
            let prompt = if pending.is_empty() { PROMPT } else { CONTINUE };
            write!(session.out(), "{prompt}")?;
            session.out().flush()?;
        }
        let Some(line) = lines.next().transpose()? else {
            break;
        };
        if let Some(c) = Command::of(&line) {
            flush(session, &mut pending)?;
            if !session.command(c)? {
                return Ok(());
            }
        } else if line.trim().is_empty() {
            flush(session, &mut pending)?;
        } else {
            pending.push_str(&line);
            pending.push('\n');
            let ends = if interactive {
                text::shape(&pending) == Shape::Whole
            } else {
                ends_before(&pending, lines.peek().and_then(|l| l.as_deref().ok()))
            };
            if ends {
                flush(session, &mut pending)?;
            }
        }
    }
    if interactive {
        writeln!(session.out())?;
    }
    flush(session, &mut pending)
}

/// Returns whether script text `pending` ends before line `next`: an indented line continues
/// a text the parser accepts, and any line but a blank one or a command continues one it
/// wants more of.
fn ends_before(pending: &str, next: Option<&str>) -> bool {
    let Some(next) = next else {
        return true;
    };
    if next.trim().is_empty() || Command::of(next).is_some() {
        return true;
    }
    match text::shape(pending) {
        Shape::Empty | Shape::Unfinished => false,
        Shape::Whole | Shape::Block => !next.starts_with([' ', '\t']),
    }
}

/// Run the text `pending` holds, unless it has no token, and empty it.
fn flush<B: Backend, O: Write, E: Write>(
    session: &mut Session<B, O, E>,
    pending: &mut String,
) -> io::Result<()> {
    let text = std::mem::take(pending);
    if text::shape(&text) == Shape::Empty {
        return Ok(());
    }
    session.run(&text)
}

#[cfg(test)]
mod tests {
    use clap::CommandFactory;

    use super::*;

    fn parse(line: &str) -> Args {
        Args::try_parse_from(line.split(' ')).unwrap_or_else(|e| panic!("{line}: {e}"))
    }

    /// Pieces of a name that stay as they are in NFC.
    const KEPT: [&str; 11] = [
        "plain",
        " ",
        "\"",
        "\\",
        "\n",
        "\r",
        "\t",
        "caf\u{e9}",
        "q\u{301}",
        "\u{d55c}",
        "\u{1f600}",
    ];
    /// Pieces that NFC changes: a composition, a singleton, a sequence of jamo and marks out of
    /// order.
    const CHANGED: [&str; 4] = [
        "cafe\u{301}",
        "\u{212b}",
        "\u{1112}\u{1161}\u{11ab}",
        "q\u{301}\u{323}",
    ];

    #[test]
    fn a_path_is_read_back_as_itself_or_refused_when_nfc_changes_it() {
        use adtb_lang::ast::{AdhocItem, Command};
        use adtb_lang::parse::{Options, parse_adhoc};

        let dir = std::env::current_dir().expect("the test has a directory");
        let mut rng = adtb_testkit::Rng::new(1);
        let (mut read_back, mut refused) = (0, 0);
        for _ in 0..400 {
            let mut changed = false;
            let mut name = String::new();
            for _ in 0..=rng.below(4) {
                let changes = rng.below(5) == 0;
                changed |= changes;
                name += rng.pick(if changes { &CHANGED[..] } else { &KEPT[..] });
            }
            name += ".adtbm";
            let path = dir.join(&name);
            let printed = quoted_path(Path::new(&name));
            if changed {
                let why = "the path is not in Unicode NFC, the form a text of the language is \
                           read in";
                let want = format!("{}: {why}", path.display());
                assert_eq!(Err(want), printed, "{name:?}");
                refused += 1;
                continue;
            }
            let text = format!("backup to {}", printed.expect("a path prints"));
            let items = parse_adhoc(&text, Options::default())
                .ok()
                .unwrap_or_else(|d| panic!("{name:?} printed as {text:?}: {d:?}"));
            let [AdhocItem::Command(Command::Backup { path: read, .. }, _)] = items.as_slice()
            else {
                panic!("{name:?} printed as {text:?} parsed as other than one backup");
            };
            assert_eq!(path.to_str(), Some(read.as_str()), "{name:?}");
            read_back += 1;
        }
        assert!(
            read_back >= 100 && refused >= 100,
            "{read_back} read back, {refused} refused"
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_path_that_is_not_utf8_is_refused() {
        use std::os::unix::ffi::OsStringExt;

        let path = PathBuf::from(std::ffi::OsString::from_vec(b"bad\xff.adtbm".to_vec()));
        let refused = quoted_path(&path).expect_err("a path of no text is refused");
        assert_eq!("bad\u{fffd}.adtbm: the path is not UTF-8", refused);
    }

    #[test]
    fn the_command_is_well_formed() {
        Args::command().debug_assert();
    }

    #[test]
    fn the_manual_invocations_parse() {
        let created = parse("adtb --create --schema shelter.adt shelter.db");
        assert!(created.create);
        assert_eq!(Some(PathBuf::from("shelter.db")), created.file);
        assert_eq!(vec![PathBuf::from("shelter.adt")], created.log.paths);
        assert_eq!(None, created.text);
        let migrated = parse("adtb --schema crm.adt --schema plan.adt crm.db -c 1");
        assert!(!migrated.create);
        assert_eq!(
            vec![PathBuf::from("crm.adt"), PathBuf::from("plan.adt")],
            migrated.log.paths
        );
        assert_eq!(Some("1".to_owned()), migrated.text);
        assert_eq!(Some(PathBuf::from("app.adt")), parse("adtb app.adt").file);
    }

    #[test]
    fn flags_may_follow_the_file() {
        let args = parse("adtb shelter.db --schema shelter.adt -c 1 --create");
        assert!(args.create);
        assert_eq!(vec![PathBuf::from("shelter.adt")], args.log.paths);
    }

    #[test]
    fn the_last_text_wins() {
        assert_eq!(Some("2".to_owned()), parse("adtb f -c 1 -c 2").text);
    }

    #[test]
    fn a_text_may_start_with_a_hyphen() {
        assert_eq!(Some("-1".to_owned()), parse("adtb f -c -1").text);
    }

    #[test]
    fn usage_errors_exit_with_two() {
        for line in [
            "adtb",
            "adtb a b",
            "adtb --nope f",
            "adtb f -c",
            "adtb f --schema",
            "adtb upgrade f",
            "adtb compact f",
            "adtb migrate f",
        ] {
            let e = Args::try_parse_from(line.split(' ')).expect_err(line);
            assert_eq!(2, e.exit_code(), "{line}");
        }
    }
}
