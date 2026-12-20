//! The wire run of a conformance file: each `run` is one ad hoc call, each `query` one call of a
//! read-only interactive transaction rolled back after it, and each `error` its statements but
//! the last as one call and the last as another in a transaction rolled back after them, as the
//! engine side of the runner makes them in process.

use std::path::Path;

use adtb::testing::Knobs;
use adtb::{CreateOptions, Database, Log, OpenOptions, TxnOptions};
use adtb_sim::{Config, Outcome as SimOutcome, Sim, SimRuntime};

use crate::engine::{deferrable, last_start, migrations};
use crate::{Difference, FIX_ROUNDS, Kind, Script, panic_message};

use super::note::recorded;
use super::side::{Ops, WireSide};
use super::{Outcome, Run, Tally, compared};

const FILE: &str = "conformance.adt";

/// The name of the one transaction a directive holds open.
const TXN: &str = "directive";

/// Returns each difference of conformance file `script` on the engine, its file scans reading
/// relative paths against `dir`, and what comparing that run with a run through the client
/// finds.
pub(crate) fn checked(script: &Script, dir: &Path) -> (Vec<Difference>, Tally) {
    let ((found, stopped), mut process) = recorded(|| crate::engine_ran(script, dir));
    let differs = match &stopped {
        Some(why) => vec![crate::differ(0, why.clone())],
        None => found,
    };
    process.stopped = stopped;
    let schemas = (script.directives().iter()).filter(|d| *d.kind() == Kind::Schema);
    for _ in schemas {
        process.skip("schema");
    }
    if process.observed.is_empty() {
        let alone = match &process.stopped {
            Some(why) => format!("the run in process stops: {why}"),
            None => "no step has a wire form".into(),
        };
        let tally = Tally {
            skipped: process.skipped,
            alone: Some(alone),
            ..Tally::default()
        };
        return (differs, tally);
    }
    (differs, compared(&process, &on_wire(script, dir)))
}

/// Returns what the wire run of conformance file `script`, its file scans reading relative paths
/// against `dir`, observed.
pub(crate) fn on_wire(script: &Script, dir: &Path) -> Run {
    let mut out = Run::default();
    let ran = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        Sim::new(0, Config::default()).run(|rt| ran(&rt, script, dir, &mut out))
    }));
    match ran {
        Ok(SimOutcome::Finished) => {}
        Ok(SimOutcome::Crashed) => out.stopped = Some("the simulated process crashes".into()),
        Err(p) => out.stopped = Some(format!("the engine panics: {}", panic_message(&*p))),
    }
    out
}

fn ran(rt: &SimRuntime, script: &Script, dir: &Path, out: &mut Run) {
    let mut directives = script.directives();
    let mut log = Log::default();
    if let [first, rest @ ..] = directives
        && *first.kind() == Kind::Schema
    {
        match migrations(first.body()) {
            Ok(ms) => log = Log::new(ms),
            Err(e) => {
                out.stopped = Some(format!("the schema is refused: {e}"));
                return;
            }
        }
        directives = rest;
    }
    let options = OpenOptions {
        create: Some(CreateOptions::default()),
        fix_rounds: Some(FIX_ROUNDS),
        file_root: Some(dir.to_path_buf()),
        file_roots: vec![".".into()],
        export_roots: vec![".".into()],
        testing: Knobs::default().with_peers_named(),
        ..OpenOptions::default()
    };
    let db = match Database::open_in(rt.clone(), FILE, &log, &options) {
        Ok(db) => db,
        Err(e) => {
            out.stopped = Some(format!("the database does not open: {e:?}"));
            return;
        }
    };
    let mut wire = WireSide::default();
    if let Err(e) = wire.leg.opened(rt, &db) {
        out.stopped = Some(e);
    }
    for d in directives {
        let mut ops = Ops {
            rt,
            db: &db,
            wire: &mut wire,
            run: out,
            line: d.line(),
        };
        match d.kind() {
            Kind::Schema => ops.run.skip("schema"),
            Kind::Run { .. } => {
                ops.text(d.body(), None, false);
            }
            Kind::Query { .. } if deferrable(d.body()) => {
                ops.text(d.body(), None, false);
            }
            Kind::Query { .. } => {
                let ro = TxnOptions {
                    read_only: true,
                    ..TxnOptions::default()
                };
                in_txn(&mut ops, &ro, &[d.body()]);
            }
            Kind::Error { .. } => in_txn(&mut ops, &TxnOptions::default(), &error_parts(d.body())),
        }
    }
    wire.leg.closing();
    if let Err(e) = db.close() {
        out.stopped = Some(format!(
            "the database does not close: {}",
            crate::refusal_text(&e)
        ));
    }
}

/// Run each of `texts` as one call of a transaction begun with `opts`, up to the first that
/// fails, then roll it back.
pub(crate) fn in_txn(ops: &mut Ops<'_>, opts: &TxnOptions, texts: &[&str]) {
    if ops.begin(TXN, opts, None).0 != Outcome::Opened {
        return;
    }
    for t in texts {
        if matches!(
            ops.text(t, Some(TXN), false),
            Outcome::Failed { .. } | Outcome::Unrun(_)
        ) {
            break;
        }
    }
    ops.rollback(TXN);
}

/// Returns the statements of an `error` directive's `body` as the calls it makes: every
/// statement but the last as one, then the last.
pub(crate) fn error_parts(body: &str) -> Vec<&str> {
    match last_start(body) {
        Some(at) if !body[..at].trim().is_empty() => vec![&body[..at], &body[at..]],
        Some(at) => vec![&body[at..]],
        None => vec![body],
    }
}
