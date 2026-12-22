//! Start `adtb serve` as a child the test owns, and run the shell against what it serves.

use std::fs::File;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Output, Stdio};
use std::sync::mpsc::{RecvTimeoutError, channel};
use std::time::Duration;

use adtb::{Log, OpenOptions};

pub(crate) const ADTB: &str = env!("CARGO_BIN_EXE_adtb");

/// How long a child has to print its addresses, or to exit once asked to.
const PATIENCE: Duration = Duration::from_secs(20);

/// Returns `path` as the text of an argument.
pub(crate) fn arg(path: &Path) -> &str {
    path.to_str().expect("a scratch path is UTF-8")
}

/// Create the database `db` from the schema `schema` and run the script `text` on it in process,
/// then map every peer of the listener `local` to the role `owner`.
pub(crate) fn create(db: &Path, schema: &str, text: &str) {
    let file = db.with_extension("schema.adt");
    std::fs::write(&file, schema).expect("the schema file is written");
    let out = shell(&["--create", "--schema", arg(&file), arg(db)], text);
    assert!(out.status.success(), "create {}: {out:?}", db.display());
    let opened = adtb::open(db, &Log::default(), &OpenOptions::default()).expect("the file opens");
    (opened.role_authority())
        .map_peer("*", "local", "owner")
        .expect("the owner role is mapped");
    opened.close().expect("the file closes");
}

/// A child process, killed and reaped when dropped unless reaped before.
struct Owned(Child);

/// Kills the child it holds when dropped while its thread panics, which ends the child's output.
struct KilledOnPanic<'a>(&'a mut Child);

impl Drop for KilledOnPanic<'_> {
    fn drop(&mut self) {
        if std::thread::panicking() && self.0.kill().is_err() {
            // It exited already; its owner reaps it.
        }
    }
}

impl Owned {
    /// Returns its exit status, waiting at most about [`PATIENCE`]; panics past it.
    fn exited(&mut self) -> ExitStatus {
        let nap = Duration::from_millis(5);
        for _ in 0..PATIENCE.as_millis() / nap.as_millis() {
            if let Some(status) = self.0.try_wait().expect("the child's status reads") {
                return status;
            }
            std::thread::sleep(nap);
        }
        panic!("the child exits within {PATIENCE:?}");
    }
}

impl Drop for Owned {
    fn drop(&mut self) {
        if matches!(self.0.try_wait(), Ok(Some(_))) {
            return;
        }
        if self.0.kill().is_err() {
            // It exited after the status was read; the wait below reaps it.
        }
        if let Err(e) = self.0.wait()
            && !std::thread::panicking()
        {
            panic!("a child is reaped: {e}");
        }
    }
}

fn drained(mut from: impl Read) -> Vec<u8> {
    let mut bytes = Vec::new();
    from.read_to_end(&mut bytes)
        .expect("a child's output reads");
    bytes
}

/// The environment variable the shell reads a server's password from.
pub(crate) const PASSWORD_VAR: &str = "ADTB_PASSWORD";

/// Returns the output of the shell run with `args`, reading `stdin`, which must exit within
/// [`PATIENCE`].
pub(crate) fn shell(args: &[&str], stdin: &str) -> Output {
    shell_with(args, None, stdin)
}

/// Returns the output of the shell run as [`shell`] runs it, with [`PASSWORD_VAR`] holding
/// `password` when given and unset otherwise.
pub(crate) fn shell_with(args: &[&str], password: Option<&str>, stdin: &str) -> Output {
    let mut command = Command::new(ADTB);
    command.env_remove(PASSWORD_VAR);
    if let Some(password) = password {
        command.env(PASSWORD_VAR, password);
    }
    let mut child = Owned(
        command
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("the shell starts"),
    );
    let out = child.0.stdout.take().expect("a piped stdout");
    let err = child.0.stderr.take().expect("a piped stderr");
    (child.0.stdin.take().expect("a piped stdin"))
        .write_all(stdin.as_bytes())
        .expect("the shell reads its stdin");
    std::thread::scope(|s| {
        let out = s.spawn(|| drained(out));
        let err = s.spawn(|| drained(err));
        Output {
            status: child.exited(),
            stdout: out.join().expect("stdout is read"),
            stderr: err.join().expect("stderr is read"),
        }
    })
}

/// Send `signal` to the process `pid`, a child of the test that it has not reaped.
pub(crate) fn signal(pid: u32, signal: i32) {
    let pid = libc::pid_t::try_from(pid).expect("a pid fits a pid_t");
    // SAFETY: `kill` reads no memory of the process.
    let sent = unsafe { libc::kill(pid, signal) };
    assert_eq!(0, sent, "signal {signal} reaches the child {pid}");
}

/// A running `adtb serve`, killed and reaped when dropped.
pub(crate) struct Served {
    child: Owned,
    stderr: PathBuf,
    /// The address it printed for each listener, in the order the flags give them.
    pub(crate) addrs: Vec<String>,
}

impl Served {
    /// Start `adtb serve DB ARGS`, its stderr in the file `stderr`. Returns it once it has
    /// printed an address for each of its `listeners`, or its exit status and stderr if it exits
    /// first.
    pub(crate) fn start(
        db: &Path,
        args: &[&str],
        listeners: usize,
        stderr: &Path,
    ) -> Result<Served, (ExitStatus, String)> {
        let child = Owned(
            Command::new(ADTB)
                .arg("serve")
                .arg(db)
                .args(args)
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(File::create(stderr).expect("the stderr file is created"))
                .spawn()
                .expect("adtb serve starts"),
        );
        let mut served = Served {
            child,
            stderr: stderr.to_owned(),
            addrs: Vec::new(),
        };
        let stdout = served.child.0.stdout.take().expect("a piped stdout");
        let (send, lines) = channel();
        let ended = std::thread::scope(|s| {
            let _killed = KilledOnPanic(&mut served.child.0);
            s.spawn(move || {
                for line in BufReader::new(stdout).lines().take(listeners) {
                    let Ok(line) = line else { return };
                    if send.send(line).is_err() {
                        return;
                    }
                }
            });
            while served.addrs.len() < listeners {
                match lines.recv_timeout(PATIENCE) {
                    Ok(line) => {
                        let addr = line.strip_prefix("listening on ");
                        served
                            .addrs
                            .push(addr.expect("a line names an address").to_owned());
                    }
                    Err(RecvTimeoutError::Disconnected) => return true,
                    Err(RecvTimeoutError::Timeout) => {
                        panic!("adtb serve prints each address within {PATIENCE:?}");
                    }
                }
            }
            false
        });
        if ended {
            let status = served.child.exited();
            return Err((status, served.stderr()));
        }
        Ok(served)
    }

    pub(crate) fn pid(&self) -> u32 {
        self.child.0.id()
    }

    /// Returns what it has written to stderr.
    pub(crate) fn stderr(&self) -> String {
        std::fs::read_to_string(&self.stderr).expect("the stderr file reads")
    }

    /// Send `sig`, then return the status it exits with and what it wrote to stderr.
    pub(crate) fn stop(mut self, sig: i32) -> (ExitStatus, String) {
        signal(self.pid(), sig);
        (self.child.exited(), self.stderr())
    }

    /// Kill it with SIGKILL and reap it.
    pub(crate) fn kill(mut self) {
        self.child.0.kill().expect("the child is killed");
        self.child.exited();
    }
}
