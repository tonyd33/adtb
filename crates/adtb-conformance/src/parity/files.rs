//! Parity of the conformance files: each `run` is one ad hoc call, each `query` one call of a
//! read-only interactive transaction rolled back after it, and each `error` its statements but
//! the last as one call and the last as another in a transaction rolled back after them, as the
//! engine side of the runner makes them.

use std::path::Path;

use adtb::{CreateOptions, Database, Log, OpenOptions, TxnOptions};
use adtb_sim::{Config, Outcome as SimOutcome, Sim, SimRuntime};

use crate::engine::{deferrable, last_start, migrations};
use crate::{FIX_ROUNDS, Kind, Script, panic_message};

use super::side::{Ops, Side, Txns, WireSide};
use super::{Outcome, Run, Tally, compared};

const FILE: &str = "conformance.adt";

/// The name of the one transaction a directive holds open.
const TXN: &str = "directive";

/// Returns what the parity of conformance file `script`, its file scans reading relative paths
/// against `dir`, finds.
pub(crate) fn conformance(script: &Script, dir: &Path) -> Tally {
    let process = run(script, dir, false);
    if process.observed.is_empty() {
        return Tally {
            skipped: process.skipped,
            ..Tally::default()
        };
    }
    compared(&process, &run(script, dir, true))
}

fn run(script: &Script, dir: &Path, wire: bool) -> Run {
    let mut out = Run::default();
    let ran = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        Sim::new(0, Config::default()).run(|rt| ran(&rt, script, dir, wire, &mut out))
    }));
    match ran {
        Ok(SimOutcome::Finished) => {}
        Ok(SimOutcome::Crashed) => out.stopped = Some("the simulated process crashes".into()),
        Err(p) => out.stopped = Some(format!("the engine panics: {}", panic_message(&*p))),
    }
    out
}

fn ran(rt: &SimRuntime, script: &Script, dir: &Path, wire: bool, out: &mut Run) {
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
        ..OpenOptions::default()
    };
    let db = match Database::open_in(rt.clone(), FILE, &log, &options) {
        Ok(db) => db,
        Err(e) => {
            out.stopped = Some(format!("the database does not open: {e:?}"));
            return;
        }
    };
    let mut side = if wire {
        let mut w = WireSide::default();
        if let Err(e) = w.leg.opened(rt, &db) {
            out.stopped = Some(e);
        }
        Side::Wire(w)
    } else {
        Side::Process
    };
    {
        let mut txns = Txns::new();
        for d in directives {
            let mut ops = Ops {
                rt,
                db: &db,
                side: &mut side,
                txns: &mut txns,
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
                Kind::Error { .. } => {
                    let body = d.body();
                    let parts = match last_start(body) {
                        Some(at) if !body[..at].trim().is_empty() => {
                            vec![&body[..at], &body[at..]]
                        }
                        Some(at) => vec![&body[at..]],
                        None => vec![body],
                    };
                    in_txn(&mut ops, &TxnOptions::default(), &parts);
                }
            }
        }
    }
    if let Side::Wire(w) = &mut side {
        w.leg.closing();
    }
    if let Err(e) = db.close() {
        out.stopped = Some(format!(
            "the database does not close: {}",
            crate::refusal_text(&e)
        ));
    }
}

/// Run each of `texts` as one call of a transaction begun with `opts`, up to the first that
/// fails, then roll it back.
fn in_txn(ops: &mut Ops<'_, '_>, opts: &TxnOptions, texts: &[&str]) {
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
