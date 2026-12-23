//! The Rust replayer: each trace's operations made through `adtb-client` against an `adtb serve`
//! child serving a copy of the trace's setup, and what they observed written as
//! `observed-rust.json`.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::Duration;

use adtb::OpenSetting;
use adtb::runtime::{Addr, Clock};
use adtb_client::{Client, Error as ClientError, Options, Password};
use adtb_sys::os::{Backend, OsRuntime};
use adtb_wire::wire::{self, Bind, Commit, Param, Type, Value, Version};
use serde_json::{Value as Json, json};

use crate::parity::{Message, Outcome, ended, replied};

use super::compare::{TRACE, absent, read, trace};
use super::json::{self, unhex};

/// How long a server has to exit once asked to.
const WAIT: Duration = Duration::from_secs(20);
const POLL: Duration = Duration::from_millis(10);

/// How long a worker with no trace to replay waits before it looks for one put in place since.
const LOOK: Duration = Duration::from_millis(250);

/// How long a server has to listen and a client waits for its next bytes: each is slower beside
/// the other replays and a check's other stages.
const REPLY: Duration = Duration::from_secs(240);

/// What a replay of every trace counted.
#[derive(Debug, Default)]
pub(crate) struct Replayed {
    pub(crate) traces: usize,
    pub(crate) ops: usize,
    pub(crate) started: usize,
    pub(crate) reaped: usize,
    pub(crate) sent: BTreeMap<Message, usize>,
    /// The bytes of every setup copy.
    copied: Bytes,
    /// The bytes on disk of the setup copies held at once, now and at most.
    held: (u64, u64),
}

/// Where one replay keeps its files: a directory for the copy of the setup and one for the
/// socket, short enough for a socket's path.
struct Slot {
    dir: PathBuf,
    sock: PathBuf,
}

/// The traces a replay has left to take, each a case's.
struct Awaited<'t> {
    dir: &'t Path,
    /// The file whose presence says that no more traces are put in place, which the replay outlasts;
    /// `None` when every trace is there.
    until: Option<&'t Path>,
    left: Mutex<Left>,
}

/// The cases whose trace was not in place when last looked for, and those whose trace was.
struct Left {
    absent: BTreeSet<String>,
    ready: Vec<String>,
}

impl Awaited<'_> {
    /// Returns the directory of the next trace, waiting until one is in place, or `None` once no
    /// more are put in place, even when every trace is taken before.
    fn next(&self) -> Option<PathBuf> {
        loop {
            // Read before the look below, which then sees every trace put in place before the file.
            let last = self.until.is_none_or(Path::exists);
            let mut left = lock(&self.left);
            if left.ready.is_empty() {
                let there = |case: &String| self.dir.join(case).join(TRACE).is_file();
                left.ready = left.absent.extract_if(.., there).collect();
            }
            if let Some(case) = left.ready.pop() {
                return Some(self.dir.join(case));
            }
            if last {
                return None;
            }
            drop(left);
            thread::sleep(LOOK);
        }
    }
}

/// Replay the trace of each case of `cases` under `dir`, `jobs` at once, against a server `adtb`
/// starts over a copy of its setup, writing `observed-rust.json` beside it. With `until`, take each
/// trace as it is put in place, until the file `until` exists. Each copy and socket lies in a
/// directory this replay makes and removes. Returns the counts it prints and each problem: a case
/// whose trace is not in place, a trace it could not replay, a server not reaped and a message of
/// the parity table never sent.
pub(crate) fn replay(
    dir: &Path,
    (cases, until): (BTreeSet<String>, Option<&Path>),
    adtb: &Path,
    jobs: usize,
) -> Result<(String, Vec<String>), String> {
    let dir = &std::path::absolute(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    let awaited = Awaited {
        dir,
        until,
        left: Mutex::new(Left {
            absent: cases,
            ready: Vec::new(),
        }),
    };
    let dirs = Dirs::made(dir)?;
    let (work, socks) = (&dirs.work, &dirs.socks);
    let counts = Mutex::new(Replayed::default());
    let problems = Mutex::new(Vec::new());
    thread::scope(|s| {
        for n in 0..jobs.max(1) {
            let slot = Slot {
                dir: work.join(n.to_string()),
                sock: socks.join(n.to_string()),
            };
            let (awaited, counts, problems) = (&awaited, &counts, &problems);
            s.spawn(move || {
                while let Some(at) = awaited.next() {
                    lock(counts).traces += 1;
                    if let Err(e) = replayed(&at, adtb, &slot, counts) {
                        lock(problems).push(format!("{}: {e}", at.display()));
                    }
                }
            });
        }
    });
    dirs.removed()?;
    let counts = counts.into_inner().unwrap_or_else(PoisonError::into_inner);
    let mut problems = problems
        .into_inner()
        .unwrap_or_else(PoisonError::into_inner);
    let left = awaited
        .left
        .into_inner()
        .unwrap_or_else(PoisonError::into_inner);
    problems.extend(left.absent.iter().map(|case| absent(case)));
    problems.sort();
    let sent: Vec<String> = (Message::ALL.iter())
        .map(|m| format!("{} {}", m.name(), counts.sent.get(m).copied().unwrap_or(0)))
        .collect();
    let out = format!(
        "replay rust: {} traces, {} operations, {} servers started, {} reaped, {jobs} at once, \
         {} bytes of setups copied, {} of them on disk, at most {} at once\n\
         replay rust: messages sent: {}\n",
        counts.traces,
        counts.ops,
        counts.started,
        counts.reaped,
        counts.copied.long,
        counts.copied.held,
        counts.held.1,
        sent.join(", ")
    );
    if counts.started != counts.reaped {
        problems.push(format!(
            "replay rust: {} servers started and {} reaped",
            counts.started, counts.reaped
        ));
    }
    for m in Message::ALL.iter().filter(|m| !counts.sent.contains_key(m)) {
        problems.push(format!("replay rust: no trace sends {}", m.name()));
    }
    Ok((out, problems))
}

/// The directories one replay keeps its copies and sockets in, removed when dropped, a panic's
/// unwinding included.
struct Dirs {
    /// The directory of copies, in the directory of the traces, named for this process.
    work: PathBuf,
    /// The directory of sockets, in the system's temporary directory, named for this process and
    /// a count, short enough for a socket's path.
    socks: PathBuf,
    removed: bool,
}

/// The prefix of a replay's directory of sockets.
const SOCKS: &str = "adtb-replay-";
/// The prefix of a replay's directory of copies.
const WORK: &str = ".replay-";

impl Dirs {
    /// Make the directories of a replay of the traces under `traces`, removing first each a replay
    /// whose process is gone left there or in the temporary directory.
    fn made(traces: &Path) -> Result<Dirs, String> {
        let temp = std::env::temp_dir();
        stale_removed(&temp, SOCKS)?;
        stale_removed(traces, WORK)?;
        let pid = std::process::id();
        let work = traces.join(format!("{WORK}{pid}"));
        fs::create_dir(&work).map_err(|e| format!("{}: {e}", work.display()))?;
        let mut dirs = Dirs {
            work,
            socks: PathBuf::new(),
            removed: false,
        };
        for n in 0.. {
            let socks = temp.join(format!("{SOCKS}{pid}-{n}"));
            match fs::create_dir(&socks) {
                Ok(()) => {
                    dirs.socks = socks;
                    return Ok(dirs);
                }
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(e) => return Err(format!("{}: {e}", socks.display())),
            }
        }
        Err("no name for a directory of sockets is free".to_owned())
    }

    /// Remove both directories.
    fn removed(mut self) -> Result<(), String> {
        self.removed = true;
        for d in [&self.work, &self.socks] {
            if d.as_os_str().is_empty() {
                continue;
            }
            fs::remove_dir_all(d).map_err(|e| format!("{}: {e}", d.display()))?;
        }
        Ok(())
    }
}

impl Drop for Dirs {
    fn drop(&mut self) {
        if self.removed {
            return;
        }
        for d in [&self.work, &self.socks] {
            if !d.as_os_str().is_empty() && fs::remove_dir_all(d).is_err() {
                // The next replay removes what is left once this process is gone.
            }
        }
    }
}

/// Remove each directory in `dir` named `PREFIX` and a pid, then any `-N`, whose process is no
/// longer alive. A directory of a pid that names a live process stays, whatever process that is.
fn stale_removed(dir: &Path, prefix: &str) -> Result<(), String> {
    for e in fs::read_dir(dir).map_err(|e| format!("{}: {e}", dir.display()))? {
        let path = e.map_err(|e| format!("{}: {e}", dir.display()))?.path();
        let Some(rest) =
            (path.file_name().and_then(|n| n.to_str())).and_then(|n| n.strip_prefix(prefix))
        else {
            continue;
        };
        let Ok(pid) = rest.split('-').next().unwrap_or_default().parse::<u32>() else {
            continue;
        };
        if !Path::new("/proc").join(pid.to_string()).exists() {
            fs::remove_dir_all(&path).map_err(|e| format!("{}: {e}", path.display()))?;
        }
    }
    Ok(())
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// A server this replayer started, stopped and reaped, and its slot's directories removed, when
/// dropped.
struct Served<'c> {
    child: Option<Child>,
    /// The directory of the copy of the setup the server serves.
    dir: PathBuf,
    sock: PathBuf,
    /// The bytes on disk of the copy.
    bytes: u64,
    counts: &'c Mutex<Replayed>,
}

impl<'c> Served<'c> {
    /// Start `adtb serve` over a copy of the setup of the trace `trace` at `at` in `slot`, with
    /// the trace's bundles and open settings.
    fn start(
        (at, trace): (&Path, &Json),
        adtb: &Path,
        slot: &Slot,
        counts: &'c Mutex<Replayed>,
    ) -> Result<(Served<'c>, Addr), String> {
        for d in [&slot.dir, &slot.sock] {
            if d.exists() {
                fs::remove_dir_all(d).map_err(|e| format!("{}: {e}", d.display()))?;
            }
        }
        fs::create_dir_all(&slot.sock).map_err(|e| format!("{}: {e}", slot.sock.display()))?;
        let mut served = Served {
            child: None,
            dir: slot.dir.clone(),
            sock: slot.sock.clone(),
            bytes: 0,
            counts,
        };
        let bytes = copied(&at.join("setup"), &slot.dir)?;
        served.bytes = bytes.held;
        {
            let mut c = lock(counts);
            c.copied.add(bytes);
            c.held.0 += served.bytes;
            c.held.1 = c.held.1.max(c.held.0);
        }
        let file = (trace["database"].as_str())
            .map(|f| slot.dir.join(f))
            .ok_or("the trace names no database file")?;
        let out = slot.dir.join("serve.out");
        let printed = fs::File::create(&out).map_err(|e| e.to_string())?;
        let err = fs::File::create(slot.dir.join("serve.err")).map_err(|e| e.to_string())?;
        let mut args: Vec<std::ffi::OsString> = Vec::new();
        for d in (trace["deploy"].as_array().into_iter().flatten()).filter_map(Json::as_str) {
            args.extend(["--bundle".into(), at.join(d).into_os_string()]);
        }
        for setting in (trace["settings"].as_array().into_iter().flatten()).filter_map(Json::as_str)
        {
            let name = setting.split_once('=').map_or(setting, |(n, _)| n);
            let named = OpenSetting::named(name)
                .ok_or_else(|| format!("the trace states no open setting `{name}`"))?;
            if named.takes_text() {
                args.extend(["--option".into(), setting.into()]);
            }
        }
        let child = Command::new(adtb)
            .arg("serve")
            .arg(&file)
            .arg("--only-asked")
            .args(args)
            .arg("--unix")
            .arg(slot.sock.join("s.sock"))
            .current_dir(&slot.dir)
            .stdin(Stdio::null())
            .stdout(printed)
            .stderr(err)
            .spawn()
            .map_err(|e| format!("{} does not start: {e}", adtb.display()))?;
        served.child = Some(child);
        lock(counts).started += 1;
        for _ in 0..REPLY.as_millis() / POLL.as_millis() {
            let text = fs::read_to_string(&out).unwrap_or_default();
            if let Some(line) = text
                .lines()
                .find_map(|l| l.strip_prefix("listening on adt://"))
            {
                return Ok((served, Addr::Unix(PathBuf::from(line))));
            }
            if let Some(c) = &mut served.child
                && let Ok(Some(status)) = c.try_wait()
            {
                let err = fs::read_to_string(served.dir.join("serve.err")).unwrap_or_default();
                return Err(format!(
                    "adtb serve exits ({status}) before it listens: {err}"
                ));
            }
            thread::sleep(POLL);
        }
        Err(format!("adtb serve does not listen within {REPLY:?}"))
    }

    /// Stop the server: SIGTERM, a bounded wait, then SIGKILL and a wait. Count it reaped when it
    /// is.
    fn stop(&mut self) {
        let Some(mut child) = self.child.take() else {
            return;
        };
        if matches!(child.try_wait(), Ok(Some(_))) {
            lock(self.counts).reaped += 1;
            return;
        }
        let term = Command::new("kill")
            .arg("-TERM")
            .arg(child.id().to_string())
            .status();
        let mut reaped = false;
        for _ in (0..WAIT.as_millis() / POLL.as_millis()).take_while(|_| term.is_ok()) {
            if matches!(child.try_wait(), Ok(Some(_))) {
                reaped = true;
                break;
            }
            thread::sleep(POLL);
        }
        if !reaped {
            reaped = child.kill().is_ok() && child.wait().is_ok();
        }
        if reaped {
            lock(self.counts).reaped += 1;
        }
    }
}

impl Drop for Served<'_> {
    fn drop(&mut self) {
        self.stop();
        for dir in [&self.dir, &self.sock] {
            if fs::remove_dir_all(dir).is_err() {
                // The replay removes the slot's directories with the rest at its end.
            }
        }
        lock(self.counts).held.0 -= self.bytes;
    }
}

/// The bytes of files: their length and what of it the filesystem holds.
#[derive(Clone, Copy, Debug, Default)]
struct Bytes {
    long: u64,
    held: u64,
}

impl Bytes {
    fn add(&mut self, other: Bytes) {
        self.long += other.long;
        self.held += other.held;
    }
}

/// Copy the directory `from` to the new directory `to`, reading and writing only the data of a file
/// with holes. Returns the bytes of the copy.
fn copied(from: &Path, to: &Path) -> Result<Bytes, String> {
    let copy = Command::new("cp")
        .args(["--recursive", "--sparse=auto", "--no-target-directory"])
        .args([from, to])
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("cp does not start: {e}"))?;
    if !copy.status.success() {
        let err = String::from_utf8_lossy(&copy.stderr);
        return Err(format!("{} is not copied: {err}", from.display()));
    }
    bytes_of(to)
}

/// Returns the bytes of the files under `dir`.
fn bytes_of(dir: &Path) -> Result<Bytes, String> {
    let failed = |e: std::io::Error| format!("{}: {e}", dir.display());
    let mut out = Bytes::default();
    for e in fs::read_dir(dir).map_err(failed)? {
        let e = e.map_err(failed)?;
        let file = e.metadata().map_err(failed)?;
        out.add(if file.is_dir() {
            bytes_of(&e.path())?
        } else {
            Bytes {
                long: file.len(),
                held: file.blocks() * 512,
            }
        });
    }
    Ok(out)
}

/// The connections of one replay by role and bundle, the outcome of each connect that failed,
/// and the open transactions by name.
struct Conns<'t> {
    rt: OsRuntime,
    addr: Addr,
    trace: &'t Json,
    open: BTreeMap<(String, Option<String>), Client<OsRuntime>>,
    failed: BTreeMap<(String, Option<String>), Outcome>,
    txns: BTreeMap<String, (u64, (String, Option<String>))>,
    /// The roles whose password is set.
    proven: BTreeSet<String>,
    sent: BTreeSet<Message>,
    /// The edition's `Error` type.
    error: Type,
}

/// Replay the trace at `at` in `slot`, writing its observed file and leaving none of an earlier
/// replay. Fails at the first operation that takes as long as a client waits for the server, as
/// neither then says what the operation's outcome is.
fn replayed(at: &Path, adtb: &Path, slot: &Slot, counts: &Mutex<Replayed>) -> Result<(), String> {
    let t = trace(at)?;
    let path = at.join("observed-rust.json");
    match fs::remove_file(&path) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
            return Err(format!("{}: {e}", path.display()));
        }
        _ => {}
    }
    let edition = adtb::edition_descriptor(adtb::EDITIONS[0], 1)?;
    let error = json::descriptor(&edition)?.error;
    let (mut served, addr) = Served::start((at, &t), adtb, slot, counts)?;
    let mut conns = Conns {
        rt: OsRuntime::new(&served.dir, Backend::Pool { threads: 2 }),
        addr,
        trace: &t,
        open: BTreeMap::new(),
        failed: BTreeMap::new(),
        txns: BTreeMap::new(),
        proven: (t["setup_roles"].as_array().into_iter().flatten())
            .filter_map(|r| r.as_str().map(str::to_owned))
            .collect(),
        sent: BTreeSet::new(),
        error,
    };
    let mut observed = Vec::new();
    for op in t["ops"].as_array().ok_or("the trace holds no ops")? {
        lock(counts).ops += 1;
        let asked = conns.rt.now();
        let out = conns.made(at, op);
        if conns.rt.now().saturating_since(asked) >= REPLY {
            for (_, c) in std::mem::take(&mut conns.open) {
                if c.close().is_err() {
                    // The server is stopped next, whatever the socket's end.
                }
            }
            return Err(format!(
                "the {} at line {} has no reply within {REPLY:?}",
                op["op"], op["line"]
            ));
        }
        if op.get("expected").is_some() {
            let mut o = json!({"line": op["line"], "op": op["op"], "outcome": out});
            if op["op"] == "call" {
                o["args"] = op["args"].clone();
            }
            observed.push(o);
        }
    }
    for (_, c) in std::mem::take(&mut conns.open) {
        if c.goodbye().is_err() {
            // The server already closed the connection.
        }
    }
    let messages: Vec<&str> = conns.sent.iter().map(|m| m.name()).collect();
    for m in &conns.sent {
        *lock(counts).sent.entry(*m).or_default() += 1;
    }
    drop(conns);
    served.stop();
    let file = json!({
        "format": "adtb-observed",
        "version": super::VERSION,
        "lang": "rust",
        "ops": observed,
        "messages": messages,
    });
    let text = serde_json::to_string_pretty(&file).map_err(|e| e.to_string())?;
    fs::write(&path, text).map_err(|e| format!("{}: {e}", path.display()))
}

impl Conns<'_> {
    /// Make operation `op` of the trace at `at`. Returns its outcome as an observed file states it.
    fn made(&mut self, at: &Path, op: &Json) -> Json {
        let key = (
            op["role"].as_str().unwrap_or_default().to_owned(),
            op["bundle"].as_str().map(str::to_owned),
        );
        let out = match op["op"].as_str().unwrap_or_default() {
            "connect" => self.connect(&key, &op["bind"]),
            "close" => {
                if let Some(c) = self.open.remove(&key)
                    && c.goodbye().is_err()
                {
                    // The server already closed the connection.
                }
                Outcome::Bound
            }
            "text" | "call" | "begin" => self.request(at, &key, op),
            "commit" | "rollback" => self.ended(op),
            kind => Outcome::Unrun(format!(
                "an operation of no kind this replayer makes: {kind}"
            )),
        };
        json::outcome(&out, &self.error)
    }

    /// Connect as `key`'s role, bound as `bind` states, setting the role's password first when
    /// the setup did not.
    fn connect(&mut self, key: &(String, Option<String>), bind: &Json) -> Outcome {
        self.open.remove(key);
        self.failed.remove(key);
        let role = &key.0;
        if !self.proven.contains(role) {
            if let Err(why) = self.password_set(role) {
                return Outcome::Unrun(why);
            }
            self.proven.insert(role.clone());
        }
        let binding = bind.is_object().then(|| {
            let hash = bind["hash"].as_str().and_then(unhex).unwrap_or_default();
            Bind {
                bundle: bind["bundle"].as_str().unwrap_or_default().to_owned(),
                version: Version {
                    number: bind["pins"]
                        .as_str()
                        .and_then(|p| p.parse().ok())
                        .unwrap_or(0),
                    hash: <[u8; 32]>::try_from(hash.as_slice()).unwrap_or([0; 32]),
                },
                catalog: None,
            }
        });
        let connected = Client::connect(&self.rt, &self.addr, &self.options(role, binding));
        if bind.is_object() && matches!(connected, Ok(_) | Err(ClientError::Handshake(_))) {
            self.sent.insert(Message::HelloBinding);
        }
        match connected {
            Ok(c) => {
                self.open.insert(key.clone(), c);
                Outcome::Bound
            }
            Err(e) => {
                let out = match e {
                    ClientError::Handshake(r) => Outcome::Unbound(format!("{:?}", r.reason)),
                    e => Outcome::Unrun(format!("the connection fails: {e}")),
                };
                self.failed.insert(key.clone(), out.clone());
                out
            }
        }
    }

    fn options(&self, role: &str, binding: Option<Bind>) -> Options {
        let password = self.trace["passwords"][role].as_str().unwrap_or_default();
        let id = self.trace["client_id"]
            .as_str()
            .and_then(unhex)
            .unwrap_or_default();
        Options {
            mechanism: "SCRAM-SHA-256".to_owned(),
            password: Some(Password(password.to_owned())),
            client_id: <[u8; 16]>::try_from(id.as_slice()).unwrap_or([0; 16]),
            wait: REPLY,
            ..Options::peer(role, binding)
        }
    }

    /// Set the password of `role` as the trace states it, as the schema owner.
    fn password_set(&self, role: &str) -> Result<(), String> {
        let mut owner = Client::connect(&self.rt, &self.addr, &self.options("owner", None))
            .map_err(|e| format!("the owner does not connect to set a password: {e}"))?;
        let password = self.trace["passwords"][role].as_str().unwrap_or_default();
        let p = Param {
            name: "p".into(),
            ty: Type::Text,
            value: Value::Text(password.to_owned()),
        };
        let text = format!("alter role {role} password p");
        let set = owner.call_text(&text, vec![p], wire::CallOptions::default());
        if owner.goodbye().is_err() {
            // The server already closed the connection.
        }
        set.map(drop)
            .map_err(|e| format!("the password of `{role}` is not set: {e}"))
    }

    /// Make the request `op` of connection `key`: a call, ad hoc text or a Begin.
    fn request(&mut self, at: &Path, key: &(String, Option<String>), op: &Json) -> Outcome {
        let named = op["txn"].as_str().filter(|_| op["op"] != "begin");
        let (txn, key) = match named {
            None => (None, key.clone()),
            Some(name) => match self.txns.get(name) {
                Some((id, k)) => (Some(*id), k.clone()),
                None => return Outcome::Unrun(format!("no transaction `{name}` is open")),
            },
        };
        let result = self.result_type(at, &key, op);
        let Some(c) = self.open.get_mut(&key) else {
            return (self.failed.get(&key).cloned())
                .unwrap_or_else(|| Outcome::Unrun("no connection is open".into()));
        };
        let opts = wire::CallOptions {
            txn,
            request: op["request"].as_str().and_then(|r| r.parse().ok()),
            ..wire::CallOptions::default()
        };
        let cancel = op["cancel"] == true;
        let sent = &mut self.sent;
        match op["op"].as_str() {
            Some("begin") => {
                let begin = wire::Begin {
                    read_only: op["read_only"] == true,
                    deferrable: op["deferrable"] == true,
                    ..wire::Begin::default()
                };
                let begun = c.begin(&begin);
                if answered(&begun) {
                    counted(sent, op, false);
                }
                match begun {
                    Ok(id) => {
                        let name = op["txn"].as_str().unwrap_or_default().to_owned();
                        self.txns.insert(name, (id, key));
                        Outcome::Opened
                    }
                    Err(e) => replied(Err(e), None),
                }
            }
            Some("call") => {
                let args = op["args"].as_str().and_then(unhex).unwrap_or_default();
                let ordinal = op["ordinal"].as_u64().unwrap_or_default();
                let stream = if cancel {
                    c.send_call_cancelled(ordinal, args, opts)
                } else {
                    c.send_call(ordinal, args, opts)
                };
                if stream.is_ok() {
                    counted(sent, op, txn.is_some());
                }
                replied(stream.and_then(|s| c.reply(s)), result.as_ref())
            }
            _ => {
                let text = op["text"].as_str().unwrap_or_default();
                let stream = if cancel {
                    c.send_text_cancelled(text, Vec::new(), opts)
                } else {
                    c.send_text(text, Vec::new(), opts)
                };
                if stream.is_ok() {
                    counted(sent, op, txn.is_some());
                }
                replied(stream.and_then(|s| c.reply(s)), None)
            }
        }
    }

    /// Returns the type of each row of call `op` on connection `key`, as the descriptor of the
    /// bundle the connection binds states it.
    fn result_type(&self, at: &Path, key: &(String, Option<String>), op: &Json) -> Option<Type> {
        if op["op"] != "call" {
            return None;
        }
        let bundle = key.1.as_ref()?;
        let text = read(&at.join("bundles").join(format!("{bundle}.json"))).ok()?;
        let d = json::descriptor(&text.to_string()).ok()?;
        let (.., calls) = d.bundle?;
        let ordinal = u32::try_from(op["ordinal"].as_u64()?).ok()?;
        match &calls.get(&ordinal)?.result {
            Type::Set(e) => Some((**e).clone()),
            t => Some(t.clone()),
        }
    }

    /// Make a Commit or Rollback.
    fn ended(&mut self, op: &Json) -> Outcome {
        let name = op["txn"].as_str().unwrap_or_default();
        let commit = op["op"] == "commit";
        let Some((txn, key)) = self.txns.remove(name) else {
            return Outcome::Unrun(format!("no transaction `{name}` is open"));
        };
        let Some(c) = self.open.get_mut(&key) else {
            return (self.failed.get(&key).cloned())
                .unwrap_or_else(|| Outcome::Unrun("no connection is open".into()));
        };
        let end = if commit {
            c.commit(&Commit {
                txn,
                request: None,
                durability: None,
            })
        } else {
            c.rollback(txn)
        };
        if answered(&end) {
            self.sent.insert(if commit {
                Message::Commit
            } else {
                Message::Rollback
            });
        }
        match end {
            Ok(end) => ended(Vec::new(), &end),
            Err(e) => replied(Err(e), None),
        }
    }
}

/// Count in `sent` the messages request `op` sent, `in_txn` when it names an open transaction.
fn counted(sent: &mut BTreeSet<Message>, op: &Json, in_txn: bool) {
    let m = match (op["op"].as_str(), in_txn, op["bundle"].is_string()) {
        (Some("call"), false, _) => Message::Call,
        (Some("call"), true, _) => Message::CallInTxn,
        (Some("begin"), _, true) => Message::Begin,
        (Some("begin"), _, false) => Message::BeginAdHoc,
        (_, false, _) => Message::CallText,
        (_, true, _) => Message::CallTextInTxn,
    };
    sent.insert(m);
    if op["cancel"] == true {
        sent.insert(Message::Cancel);
    }
}

/// Returns whether the server answered the request `got` is the outcome of, and so the client
/// wrote it: a failure the server did not send leaves that unknown.
fn answered<T>(got: &Result<T, ClientError>) -> bool {
    matches!(got, Ok(_) | Err(ClientError::Server(_)))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A replay's directories go when it unwinds from a panic, and a directory another replay left
    /// goes only once that replay's process is gone.
    #[test]
    fn a_replay_removes_its_directories_on_a_panic_and_a_dead_replays_only() {
        let traces = Dirs::made(&std::env::temp_dir()).expect("a directory is made");
        let root = traces.socks.clone();
        let made = Dirs::made(&root).expect("the directories are made");
        let (work, socks) = (made.work.clone(), made.socks.clone());
        let returned = std::panic::catch_unwind(move || {
            let _held = made;
            panic!("a replay thread panics");
        });
        assert_eq!(None, returned.ok(), "the replay panicked");
        assert_eq!((false, false), (work.exists(), socks.exists()));
        let mut gone = Command::new("true").spawn().expect("a child starts");
        gone.wait().expect("the child is reaped");
        let dead = root.join(format!("{WORK}{}", gone.id()));
        let live = root.join(format!("{WORK}{}", std::process::id()));
        for d in [&dead, &live] {
            fs::create_dir(d).expect("a directory is made");
        }
        stale_removed(&root, WORK).expect("the stale directories are removed");
        assert_eq!((false, true), (dead.exists(), live.exists()));
        fs::remove_dir(&live).expect("the live directory is removed");
        traces.removed().expect("the directories are removed");
    }
}
