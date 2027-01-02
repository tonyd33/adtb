//! The wire run of a conformance file: each `run` is one ad hoc call, each `query` one call of a
//! read-only interactive transaction rolled back after it, and each `error` its statements but
//! the last as one call and the last as another in a transaction rolled back after them, as the
//! engine side of the runner makes them in process.

use std::path::Path;
use std::time::Duration;

use adtb::{Database, Log, OpenOptions, TxnOptions};
use adtb_sim::{Config, Outcome as SimOutcome, Sim, SimRuntime};

use crate::engine::{deferrable, last_start, migrations};
use crate::trace;
use crate::{Difference, Directive, Kind, Script, panic_message};

use super::note::recorded;
use super::side::{Ops, WireSide};
use super::{Outcome, Run, Tally, compared, open_settings, prepared};

const FILE: &str = "conformance.adt";

/// The name of the one transaction a directive holds open.
const TXN: &str = "directive";

/// Returns each difference of conformance file `script` on the engine, its file scans reading
/// relative paths against `dir`, and what comparing that run with a run through the client
/// finds, writing the trace of the case of this name under the directory `export` names.
pub(crate) fn checked(
    script: &Script,
    dir: &Path,
    export: Option<(&Path, &str)>,
) -> (Vec<Difference>, Tally) {
    let ((found, stopped), mut process) = recorded(|| crate::engine_ran(script, dir));
    let differs = match &stopped {
        Some(why) => vec![crate::differ(0, why.clone())],
        None => found,
    };
    process.stopped = stopped;
    for d in script.directives() {
        process.state(d.line(), d.body());
    }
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
    let wire = on_wire(script, dir);
    let mut tally = compared(&process, &wire);
    if let Some((to, name)) = export {
        let case = trace::Case {
            name,
            process: &process,
            wire: &wire,
            cut: None,
            left_out: std::collections::BTreeMap::new(),
            setup: Ok(setup(script, dir, &wire)),
        };
        let (export, typed) = trace::export(to, &case);
        tally.export = Some(export);
        tally.typed = typed;
    }
    (differs, tally)
}

/// Returns the setup run of conformance file `script`, whose run over the wire is `wire`: its
/// schema's database, the password of each role `wire` connects as set, on a simulator whose wall clock starts now, with the files it leaves.
fn setup(script: &Script, dir: &Path, wire: &Run) -> Run {
    let mut out = Run::default();
    let wall_origin = trace::setup_origin(dir);
    let config = Config {
        wall_origin,
        ..Config::default()
    };
    let mut sim = Sim::new(0, config);
    let ran = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        sim.run(|rt| match opened(&rt, script, dir) {
            Err(why) => out.stopped = Some(why),
            Ok((db, _)) => {
                out.database = Some(FILE.to_owned());
                let bodies: Vec<_> = (script.directives().iter())
                    .map(|d| d.body().to_owned())
                    .collect();
                match prepared(&db, &bodies, &wire.sent).and_then(|r| Ok((r, open_settings(&db)?)))
                {
                    Ok((roles, settings)) => (out.roles, out.settings) = (roles, settings),
                    Err(why) => out.stopped = Some(why),
                }
                if let Err(e) = db.close() {
                    out.stopped = Some(crate::refusal_text(&e));
                }
            }
        })
    }));
    match ran {
        Ok(SimOutcome::Finished) => {
            out.files = sim.files();
            out.ended = Some(wall_origin + Duration::from_nanos(sim.now().as_nanos()));
        }
        Ok(SimOutcome::Crashed) => out.stopped = Some("the simulated process crashes".into()),
        Err(p) => out.stopped = Some(format!("the engine panics: {}", panic_message(&*p))),
    }
    out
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

/// Returns the database of conformance file `script`, opened with its schema, and the directives
/// after the schema, or why it does not open.
fn opened<'s>(
    rt: &SimRuntime,
    script: &'s Script,
    dir: &Path,
) -> Result<(Database<SimRuntime>, &'s [Directive]), String> {
    let mut directives = script.directives();
    let mut log = Log::default();
    if let [first, rest @ ..] = directives
        && *first.kind() == Kind::Schema
    {
        let ms = migrations(first.body()).map_err(|e| format!("the schema is refused: {e}"))?;
        log = Log::new(ms);
        directives = rest;
    }
    crate::files::take_in(rt, dir);
    let options = crate::engine::options(dir);
    let options = OpenOptions {
        file_roots: vec![".".into()],
        export_roots: vec![".".into()],
        ..options
    };
    let db = Database::open_in(rt.clone(), FILE, &log, &options)
        .map_err(|e| format!("the database does not open: {e:?}"))?;
    Ok((db, directives))
}

fn ran(rt: &SimRuntime, script: &Script, dir: &Path, out: &mut Run) {
    let (db, directives) = match opened(rt, script, dir) {
        Ok(opened) => opened,
        Err(why) => {
            out.stopped = Some(why);
            return;
        }
    };
    let mut wire = WireSide::default();
    if let Err(e) = wire.leg.opened(rt, &db) {
        out.stopped = Some(e);
    }
    for d in directives {
        wire.leg.line = d.line();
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
    out.sent = std::mem::take(&mut wire.leg.sent);
    if let Some(why) = wire.leg.broken {
        out.stopped.get_or_insert(why);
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
pub(crate) fn in_txn(ops: &mut Ops<'_>, opts: &TxnOptions, texts: &[&str]) {
    if ops.begin(TXN, opts, None).0 != Outcome::Opened {
        return;
    }
    for t in texts {
        if !matches!(ops.text(t, Some(TXN), false), Outcome::Done { .. }) {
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
