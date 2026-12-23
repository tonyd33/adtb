//! The Rust replayer: each trace's operations made through `adtb-client` against an `adtb serve`
//! child serving a copy of the trace's setup, and what they observed written as
//! `observed-rust.json`.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::Duration;

use adtb::runtime::Addr;
use adtb_client::{Client, Error as ClientError, Options, Password};
use adtb_sys::os::{Backend, OsRuntime};
use adtb_wire::wire::{self, Bind, Commit, Param, Type, Value, Version};
use serde_json::{Value as Json, json};

use crate::parity::{Message, Outcome, ended, replied};

use super::compare::{read, trace, traces};
use super::json::{self, unhex};

/// How long a server has to print that it listens, and to exit once asked to.
const WAIT: Duration = Duration::from_secs(20);
const POLL: Duration = Duration::from_millis(10);

/// What a replay of every trace counted.
#[derive(Debug, Default)]
pub(crate) struct Replayed {
    pub(crate) traces: usize,
    pub(crate) ops: usize,
    pub(crate) started: usize,
    pub(crate) reaped: usize,
    pub(crate) sent: BTreeMap<Message, usize>,
}

/// Replay each trace under `dir` against a server `adtb` starts, writing `observed-rust.json`
/// beside it. Returns the counts it prints and each problem: a trace it could not replay, a
/// server not reaped and, with every trace replayed, a message of the parity table never sent.
pub(crate) fn replay(dir: &Path, adtb: &Path) -> Result<(String, Vec<String>), String> {
    let mut counts = Replayed::default();
    let mut problems = Vec::new();
    for at in traces(dir)? {
        counts.traces += 1;
        if let Err(e) = replayed(&at, adtb, &mut counts) {
            problems.push(format!("{}: {e}", at.display()));
        }
    }
    let sent: Vec<String> = (Message::ALL.iter())
        .map(|m| format!("{} {}", m.name(), counts.sent.get(m).copied().unwrap_or(0)))
        .collect();
    let out = format!(
        "replay rust: {} traces, {} operations, {} servers started, {} reaped\n\
         replay rust: messages sent: {}\n",
        counts.traces,
        counts.ops,
        counts.started,
        counts.reaped,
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

/// A server this replayer started, stopped and reaped, and its directories removed, when
/// dropped.
struct Served {
    child: Option<Child>,
    /// The directory of the database file the server serves.
    dir: PathBuf,
    /// The directory of its socket, short enough for a socket's path.
    sock: PathBuf,
}

impl Served {
    /// Start `adtb serve` over a copy of the setup of the trace at `at` in a fresh directory.
    fn start(
        at: &Path,
        trace: &Json,
        adtb: &Path,
        counts: &mut Replayed,
    ) -> Result<(Served, Addr), String> {
        let dir = at.join("replay-rust");
        if dir.exists() {
            fs::remove_dir_all(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
        }
        copied(&at.join("setup"), &dir)?;
        let file = (trace["database"].as_str())
            .map(|f| dir.join(f))
            .ok_or("the trace names no database file")?;
        let sock = std::env::temp_dir().join(format!("adtb-replay-{}", std::process::id()));
        if sock.exists() {
            fs::remove_dir_all(&sock).map_err(|e| format!("{}: {e}", sock.display()))?;
        }
        fs::create_dir(&sock).map_err(|e| format!("{}: {e}", sock.display()))?;
        let out = dir.join("serve.out");
        let printed = fs::File::create(&out).map_err(|e| e.to_string())?;
        let err = fs::File::create(dir.join("serve.err")).map_err(|e| e.to_string())?;
        let deploy = (trace["deploy"].as_array().into_iter().flatten())
            .filter_map(Json::as_str)
            .flat_map(|d| {
                [
                    std::ffi::OsString::from("--bundle"),
                    at.join(d).into_os_string(),
                ]
            });
        let child = Command::new(adtb)
            .arg("serve")
            .arg(&file)
            .args(deploy)
            .arg("--unix")
            .arg(sock.join("s.sock"))
            .stdin(Stdio::null())
            .stdout(printed)
            .stderr(err)
            .spawn()
            .map_err(|e| format!("{} does not start: {e}", adtb.display()))?;
        counts.started += 1;
        let mut served = Served {
            child: Some(child),
            dir,
            sock,
        };
        for _ in 0..WAIT.as_millis() / POLL.as_millis() {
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
        Err(format!("adtb serve does not listen within {WAIT:?}"))
    }

    /// Stop the server: SIGTERM, a bounded wait, then SIGKILL and a wait. Returns whether it was
    /// reaped.
    fn stop(&mut self) -> bool {
        let Some(mut child) = self.child.take() else {
            return false;
        };
        let term = Command::new("kill")
            .arg("-TERM")
            .arg(child.id().to_string())
            .status();
        for _ in (0..WAIT.as_millis() / POLL.as_millis()).take_while(|_| term.is_ok()) {
            if matches!(child.try_wait(), Ok(Some(_))) {
                return true;
            }
            thread::sleep(POLL);
        }
        child.kill().is_ok() && child.wait().is_ok()
    }
}

impl Drop for Served {
    fn drop(&mut self) {
        self.stop();
        for dir in [&self.dir, &self.sock] {
            if fs::remove_dir_all(dir).is_err() {
                // The directory is removed again before the next replay that makes it.
            }
        }
    }
}

/// Copy the files under `from` to `to`, keeping the tree.
fn copied(from: &Path, to: &Path) -> Result<(), String> {
    fs::create_dir_all(to).map_err(|e| format!("{}: {e}", to.display()))?;
    for e in fs::read_dir(from).map_err(|e| format!("{}: {e}", from.display()))? {
        let p = e.map_err(|e| e.to_string())?.path();
        let name = p.file_name().ok_or("a file with no name")?;
        if p.is_dir() {
            copied(&p, &to.join(name))?;
        } else {
            let bytes = fs::read(&p).map_err(|e| format!("{}: {e}", p.display()))?;
            super::sparse(&to.join(name), &bytes)?;
        }
    }
    Ok(())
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

/// Replay the trace at `at`, writing its observed file.
fn replayed(at: &Path, adtb: &Path, counts: &mut Replayed) -> Result<(), String> {
    let t = trace(at)?;
    let edition = adtb::edition_descriptor(adtb::EDITIONS[0], 1)?;
    let error = json::descriptor(&edition)?.error;
    let (mut served, addr) = Served::start(at, &t, adtb, counts)?;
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
        counts.ops += 1;
        let out = conns.made(at, op);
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
        *counts.sent.entry(*m).or_default() += 1;
    }
    drop(conns);
    if served.stop() {
        counts.reaped += 1;
    }
    let file = json!({
        "format": "adtb-observed",
        "version": super::VERSION,
        "lang": "rust",
        "ops": observed,
        "messages": messages,
    });
    let text = serde_json::to_string_pretty(&file).map_err(|e| e.to_string())?;
    let path = at.join("observed-rust.json");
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
        if bind.is_object() {
            self.sent.insert(Message::HelloBinding);
        }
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
        match Client::connect(&self.rt, &self.addr, &self.options(role, binding)) {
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
        self.count(op, txn.is_some());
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
        match op["op"].as_str() {
            Some("begin") => {
                let begin = wire::Begin {
                    read_only: op["read_only"] == true,
                    deferrable: op["deferrable"] == true,
                    ..wire::Begin::default()
                };
                match c.begin(&begin) {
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
                let sent = if cancel {
                    c.send_call_cancelled(ordinal, args, opts)
                } else {
                    c.send_call(ordinal, args, opts)
                };
                replied(sent.and_then(|s| c.reply(s)), result.as_ref())
            }
            _ => {
                let text = op["text"].as_str().unwrap_or_default();
                let sent = if cancel {
                    c.send_text_cancelled(text, Vec::new(), opts)
                } else {
                    c.send_text(text, Vec::new(), opts)
                };
                replied(sent.and_then(|s| c.reply(s)), None)
            }
        }
    }

    /// Count the messages request `op` sends, `in_txn` when it names an open transaction.
    fn count(&mut self, op: &Json, in_txn: bool) {
        let m = match (op["op"].as_str(), in_txn, op["bundle"].is_string()) {
            (Some("call"), false, _) => Message::Call,
            (Some("call"), true, _) => Message::CallInTxn,
            (Some("begin"), _, true) => Message::Begin,
            (Some("begin"), _, false) => Message::BeginAdHoc,
            (_, false, _) => Message::CallText,
            (_, true, _) => Message::CallTextInTxn,
        };
        self.sent.insert(m);
        if op["cancel"] == true {
            self.sent.insert(Message::Cancel);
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
        self.sent.insert(if commit {
            Message::Commit
        } else {
            Message::Rollback
        });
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
        match end {
            Ok(end) => ended(Vec::new(), &end),
            Err(e) => replied(Err(e), None),
        }
    }
}
