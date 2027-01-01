//! Traces: the operations of each case's run over the wire, as the Rust client made them, with
//! the outcome the run in process observed, the database file they start from and the
//! descriptor of each bundle they bind, for a client in another language to replay; and the
//! comparison of what a replay observed with the trace.

pub(crate) mod certs;
pub(crate) mod compare;
mod form;
pub(crate) mod json;
pub(crate) mod replay;

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{Seek, SeekFrom, Write};
use std::path::Path;

use std::time::{Duration, SystemTime};

use adtb::runtime::Clock;
use adtb_sys::os::{Backend, OsRuntime};
use serde_json::{Map, Value as Json, json};

use crate::parity::{CLIENT, Export, Outcome, Run, hex, password};
use crate::runner::slow;

use json::DescribedBundle;

/// The trace format version this writes.
pub(crate) const VERSION: u64 = 6;

/// The kinds of step a setup may hold: schemas, roles, grants, registrations, bundles deployed at
/// an open, reopens and seeds.
pub(crate) const SETUP: [&str; 11] = [
    "Seed", "Schema", "schema", "Migrate", "Log", "Role", "DropRole", "Grant", "Register",
    "Bundle", "Reopen",
];

/// The kinds of step past the setup a trace leaves out, as they change nothing a later operation
/// observes.
pub(crate) const LEFT_OUT: [&str; 7] = [
    "Probe",
    "ProbeArrow",
    "ProbeChecked",
    "ProbeChecks",
    "ProbeLocks",
    "ProbeWire",
    "Name",
];

/// What one case's export starts from.
pub(crate) struct Case<'a> {
    /// The case's name, as the runner shows it.
    pub(crate) name: &'a str,
    /// What the run in process observed.
    pub(crate) process: &'a Run,
    /// What the run over the wire observed, with the operations the client made.
    pub(crate) wire: &'a Run,
    /// The line and kind of the first step past the setup with no wire form that the trace
    /// does not leave out.
    pub(crate) cut: Option<(usize, String)>,
    pub(crate) left_out: BTreeMap<String, usize>,
    /// The setup run's files and roles, or the kind of setup step that leaves the case
    /// unexported.
    pub(crate) setup: Result<Run, String>,
}

/// How far before the host's clock a setup run's starts. The simulated clock can run ahead of the
/// host's, and a server started on what the setup left must read a time after every one it stored.
const LEAD: Duration = Duration::from_secs(60);

/// Returns where the wall clock of a setup run starts, the host's clock read through a runtime over
/// `dir`.
pub(crate) fn setup_origin(dir: &Path) -> SystemTime {
    now(dir) - LEAD
}

/// Returns the host's wall clock, read through a runtime over `dir`.
fn now(dir: &Path) -> SystemTime {
    OsRuntime::new(dir, Backend::Pool { threads: 1 }).wall()
}

/// Write the trace of `case` under `dir`. Returns what it exported and the calls of the run over
/// the wire whose result type it checked against their bundle's descriptor, every call of a
/// bundle whose descriptor the tool writes, whether or not the case is exported.
pub(crate) fn export(dir: &Path, case: &Case<'_>) -> (Export, usize) {
    let failed = |why: String| Export::Failed(format!("{}: {why}", case.name));
    let (bundles, typed) = match typed(case.wire) {
        Ok(t) => t,
        Err(why) => return (failed(why), 0),
    };
    let export = match traced(dir, case, &bundles, typed) {
        Ok(Ok(ops)) => Export::Traced {
            ops,
            cut: case.cut.as_ref().map(|(_, k)| k.clone()),
        },
        Ok(Err(kind)) => Export::Unexported(kind),
        Err(why) => failed(why),
    };
    (export, typed)
}

/// Returns the descriptor of each bundle `wire` registers, and the calls of `wire` it checked:
/// each call's result type as the server gave it equals the one its bundle's descriptor gives,
/// the element type for a set. Fails on the first that differs.
fn typed(wire: &Run) -> Result<(Described, usize), String> {
    let bundles = described(&wire.bundles)?;
    let mut checked = 0;
    for op in wire.sent.iter().filter(|op| op["op"] == "call") {
        let (Some(bundle), Some(ordinal)) = (op["bundle"].as_str(), op["ordinal"].as_u64()) else {
            continue;
        };
        let Some(call) = callable(&bundles, bundle, ordinal) else {
            continue;
        };
        let Some(server) = op["server_result"].as_str() else {
            continue;
        };
        let element = match &call.result {
            adtb_wire::wire::Type::Set(e) => &**e,
            t => t,
        };
        let server = json::unhex(server).and_then(|b| json::described(&b));
        if server.as_ref() != Some(element) {
            return Err(format!(
                "the descriptor of `{bundle}` gives call {ordinal} the result {element:?}, and the \
                 server {server:?}"
            ));
        }
        checked += 1;
    }
    Ok((bundles, checked))
}

fn callable<'d>(bundles: &'d Described, bundle: &str, ordinal: u64) -> Option<&'d json::Call> {
    let (_, d) = bundles.get(bundle)?;
    let DescribedBundle { calls, .. } = d.bundle.as_ref()?;
    calls.get(&u32::try_from(ordinal).ok()?)
}

/// Returns the operations of the trace of `case` written under `dir`, the kind of step or the
/// reason that leaves it unexported, or why the export fails.
fn traced(
    dir: &Path,
    case: &Case<'_>,
    bundles: &Described,
    typed: usize,
) -> Result<Result<usize, String>, String> {
    let setup = match &case.setup {
        Ok(s) => s,
        Err(kind) => return Ok(Err(kind.clone())),
    };
    for (run, side) in [(case.process, "in process"), (case.wire, "over the wire")] {
        if run.stopped.is_some() {
            return Ok(Err(format!("the run {side} stops")));
        }
    }
    if let Some(why) = &setup.stopped {
        return Err(format!("the setup run stops: {why}"));
    }
    if setup.ended.is_none_or(|ended| ended > now(dir)) {
        return Err("the setup run's clock ends past the host's".into());
    }
    let database = match &setup.database {
        Some(file) if setup.files.contains_key(file) => file,
        Some(file) => return Err(format!("the setup run leaves no file {file}")),
        None => return Err("the setup run opens no database".into()),
    };
    let before = |line: usize| case.cut.as_ref().is_none_or(|(at, _)| line < *at);
    let expected: Vec<_> = (case.process.observed.iter())
        .filter(|o| before(o.line))
        .collect();
    let ops: Vec<&Json> = (case.wire.sent.iter())
        .filter(|op| op["line"].as_u64().is_some_and(|l| before(l as usize)))
        .collect();
    let observed = ops.iter().filter(|op| op["observed"] == true).count();
    if observed != expected.len() {
        return Ok(Err("the runs part".into()));
    }
    let error = json::error_type()?;
    let mut out = Vec::new();
    let mut paired = expected.into_iter();
    let mut roles: BTreeSet<String> = setup.roles.iter().cloned().collect();
    let mut bound = BTreeSet::new();
    for op in ops {
        roles.extend(op["role"].as_str().map(str::to_owned));
        let mut op = op.as_object().cloned().unwrap_or_default();
        if let Some(b) = op.get("bundle").and_then(Json::as_str) {
            bound.insert(b.to_owned());
        }
        if op.remove("observed") == Some(Json::Bool(true)) {
            let o = paired
                .next()
                .ok_or("an operation observed past the run in process")?;
            let mut expected = json::outcome(&o.outcome, &error)
                .map_err(|why| format!("line {}: not run in process: {why}", o.line))?;
            if let Outcome::Failed { shown, .. } = &o.outcome {
                expected["failed"]["shown"] = json!(shown);
            }
            op.insert("expected".into(), expected);
        }
        if op["op"] == "call" {
            called(&mut op, bundles);
        }
        out.push(Json::Object(op));
    }
    let slow = slow_of(case.name, &out)?;
    let at = dir.join(case.name);
    if at.exists() {
        fs::remove_dir_all(&at).map_err(|e| format!("{}: {e}", at.display()))?;
    }
    // An absolute name is a file of the host the case took in, which joining would overwrite.
    for (name, bytes) in &setup.files {
        if Path::new(name).is_relative() {
            sparse(&at.join("setup").join(name), bytes)?;
        }
    }
    let mut deploy = Vec::new();
    for (i, text) in setup.deployed.iter().enumerate() {
        let name = format!("deploy/{i:02}.adb");
        written(&at.join(&name), text.as_bytes())?;
        deploy.push(name);
    }
    for name in &bound {
        if let Some((text, _)) = bundles.get(name) {
            written(
                &at.join("bundles").join(format!("{name}.json")),
                text.as_bytes(),
            )?;
        }
    }
    let trace = json!({
        "format": "adtb-trace",
        "version": VERSION,
        "case": case.name,
        "client_id": hex(&CLIENT),
        "passwords": roles.iter().map(|r| (r.clone(), json!(password(r)))).collect::<Map<_, _>>(),
        "setup_roles": setup.roles,
        "deploy": deploy,
        "database": database,
        "settings": setup.settings,
        "cut": case.cut.as_ref().map(|(line, kind)| json!({"line": line, "kind": kind})),
        "left_out": case.left_out,
        "typed": typed,
        "slow": slow,
        "ops": out,
    });
    let text = serde_json::to_string_pretty(&trace).map_err(|e| e.to_string())?;
    written(&at.join(compare::TRACE), text.as_bytes())?;
    Ok(Ok(trace["ops"].as_array().map_or(0, Vec::len)))
}

/// Returns why a replay of `case` may take long over an operation of `ops`, by its line. Fails on a
/// line listed where none is.
fn slow_of(case: &str, ops: &[Json]) -> Result<Json, String> {
    let mut out = Map::new();
    for (line, why) in slow(case)? {
        if !ops.iter().any(|op| op["line"] == line) {
            return Err(format!(
                "replay-slow.txt lists line {line}, where the trace has no operation"
            ));
        }
        out.insert(line.to_string(), json!(why));
    }
    Ok(Json::Object(out))
}

/// The descriptor of each bundle by name: its text and what it reads as.
type Described = BTreeMap<String, (String, json::Descriptor)>;

/// Returns the descriptor of each bundle of `bundles` that checks, each a bundle file with the
/// log it is checked over, by name, the last registered of a name kept.
fn described(bundles: &[(Vec<String>, String)]) -> Result<Described, String> {
    let mut out = BTreeMap::new();
    for (log, text) in bundles {
        let log: Vec<&str> = log.iter().map(String::as_str).collect();
        let Ok(d) = adtb::bundle_descriptor(&log, text) else {
            continue;
        };
        let read = json::descriptor(&d)?;
        let Some(DescribedBundle { name, .. }) = &read.bundle else {
            return Err("a bundle's descriptor names no bundle".into());
        };
        out.insert(name.clone(), (d, read));
    }
    Ok(out)
}

/// Add to call `op` its callable's name and its arguments' value JSON, as its bundle's
/// descriptor reads them.
fn called(op: &mut Map<String, Json>, bundles: &Described) {
    op.remove("server_result");
    let bundle = op.get("bundle").and_then(Json::as_str).unwrap_or_default();
    let ordinal = op.get("ordinal").and_then(Json::as_u64).unwrap_or_default();
    let Some(call) = callable(bundles, bundle, ordinal) else {
        op.insert("name".into(), Json::Null);
        op.insert("args_value".into(), Json::Null);
        return;
    };
    let types: Vec<_> = call.params.iter().map(|(_, t)| t).collect();
    let args = op.get("args").and_then(Json::as_str).and_then(json::unhex);
    let rendered = args.and_then(|a| json::values(&types, &a)).and_then(|vs| {
        (call.params.iter().zip(&vs))
            .map(|((n, t), v)| Some((n.clone(), json::value(t, v)?)))
            .collect::<Option<Map<_, _>>>()
    });
    op.insert("name".into(), json!(call.name));
    op.insert("args_value".into(), json!(rendered));
}

fn written(path: &Path, bytes: &[u8]) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("{}: {e}", parent.display()))?;
    }
    fs::write(path, bytes).map_err(|e| format!("{}: {e}", path.display()))
}

/// Write `bytes` to the new file `path`, leaving each block of zeros a hole.
fn sparse(path: &Path, bytes: &[u8]) -> Result<(), String> {
    const BLOCK: usize = 4096;
    let failed = |e: std::io::Error| format!("{}: {e}", path.display());
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(failed)?;
    }
    let mut f = fs::File::create(path).map_err(failed)?;
    f.set_len(bytes.len() as u64).map_err(failed)?;
    for (i, block) in bytes.chunks(BLOCK).enumerate() {
        if *block != [0; BLOCK][..block.len()] {
            f.seek(SeekFrom::Start((i * BLOCK) as u64))
                .map_err(failed)?;
            f.write_all(block).map_err(failed)?;
        }
    }
    Ok(())
}
