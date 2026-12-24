//! Run conformance scripts on the engine and report each difference from what they state.

use std::path::Path;

use adtb::runtime::Runtime;
use adtb::{
    AdHocTransaction, CallOptions, CreateOptions, Database, DynRows, Error, Log, OpenOptions,
    TxnCallOptions, TxnOptions, Value,
};
use adtb_lang::ast::{AdhocItem, SchemaFile, TxnOption};
use adtb_lang::check::schema_migration;
use adtb_lang::parse::{Options, parse_adhoc, parse_schema};
use adtb_lang::textual::{self, Form};
use adtb_lang::types::Ty;

use crate::parity::{noted_begin, noted_end, noted_in, noted_text};
use crate::{
    Difference, Directive, FIX_ROUNDS, Got, Kind, Script, differ, differ_got, modules, repeated,
};

const FILE: &str = "conformance.adt";

/// Run `script` against a fresh database file of the engine under `rt`. Returns every
/// directive whose outcome differs from the script and, under feature `scripts`, a difference at
/// line 0 when the planner's validator refused a plan in this process while it ran. A file scan
/// reads a relative path against the working directory.
pub fn run_engine<R: Runtime>(rt: R, script: &Script) -> Vec<Difference> {
    run_engine_in(rt, script, Path::new(""))
}

/// Returns the options a run of a conformance file opens its database with, relative paths read
/// against `dir`. With the `scripts` feature a run compared with another has no background vacuum,
/// as no engine script has.
pub(crate) fn options(dir: &Path) -> OpenOptions {
    OpenOptions {
        create: Some(CreateOptions::default()),
        fix_rounds: Some(FIX_ROUNDS),
        file_root: Some(dir.to_path_buf()),
        #[cfg(feature = "scripts")]
        testing: adtb::testing::Knobs::without_background_vacuum(),
        ..OpenOptions::default()
    }
}

/// Run `script` as [`run_engine`] does, a file scan reading a relative path against `dir`.
pub fn run_engine_in<R: Runtime>(rt: R, script: &Script, dir: &Path) -> Vec<Difference> {
    #[cfg(feature = "scripts")]
    let refused = plans_refused();
    let mut directives = script.directives();
    let mut log = Log::default();
    if let [first, rest @ ..] = directives
        && *first.kind() == Kind::Schema
    {
        match migrations(first.body()) {
            Ok(ms) => log = Log::new(ms),
            Err(e) => return vec![differ(first.line(), format!("the schema is refused: {e}"))],
        }
        directives = rest;
    }
    let options = options(dir);
    crate::parity::at(Some(0));
    #[cfg(feature = "scripts")]
    let options = OpenOptions {
        testing: if crate::parity::noting() {
            options.testing
        } else {
            adtb::testing::Knobs::default()
        },
        ..options
    };
    let db = match Database::open_in(rt, FILE, &log, &options) {
        Ok(db) => db,
        Err(e) => {
            let line = script.directives().first().map_or(0, Directive::line);
            return vec![differ(line, format!("the database does not open: {e:?}"))];
        }
    };
    let mut out = Vec::new();
    for d in directives {
        if *d.kind() == Kind::Schema {
            out.push(differ(d.line(), "`schema` is the first directive"));
            break;
        }
        crate::parity::at(Some(d.line()));
        if let Err(e) = directive(&db, d) {
            out.push(e);
        }
    }
    #[cfg(feature = "scripts")]
    if plans_refused() > refused {
        let n = plans_refused() - refused;
        out.push(differ(
            0,
            format!("the planner's validator refused {n} plans"),
        ));
    }
    if let Err(e) = db.close() {
        out.push(differ(
            0,
            format!("the database does not close: {}", shown(&e)),
        ));
    }
    out
}

/// Returns how many plans the planner's validator refused in this process.
#[cfg(feature = "scripts")]
fn plans_refused() -> u64 {
    use adtb::testing::{PlanCheck, plans_checked};
    plans_checked().get(PlanCheck::Refused)
}

/// Returns the migration of each module file of the schema `body`, each as
/// [`schema_migration`] replays it over the other module files, or the errors of the first that
/// does not parse or check.
pub fn migrations(body: &str) -> Result<Vec<String>, String> {
    declared(body)
        .map(|(log, _)| log)
        .map_err(|(module, ms)| match module {
            Some(m) => format!("module {m}: {}", ms.join("; ")),
            None => ms.join("\n"),
        })
}

/// The module a schema's messages are about, none for one that does not parse, and the messages.
pub(crate) type Unchecked = (Option<String>, Vec<String>);

/// Returns the migrations [`migrations`] does and the module files they come from, or the
/// messages of the errors of the first module file that does not parse, each with its position,
/// or that does not check, with its module.
pub(crate) fn declared(body: &str) -> Result<(Vec<String>, Vec<SchemaFile>), Unchecked> {
    let texts = modules(body);
    let mut files = Vec::with_capacity(texts.len());
    for t in &texts {
        let parsed = parse_schema(t, Options::default())
            .ok()
            .map_err(|ds| (None, ds.iter().map(|d| d.render(t)).collect()))?;
        files.push(parsed);
    }
    let mut out = Vec::with_capacity(files.len());
    for (i, file) in files.iter().enumerate() {
        let others: Vec<SchemaFile> = files
            .iter()
            .enumerate()
            .filter(|&(j, _)| j != i)
            .map(|(_, f)| f.clone())
            .collect();
        let m = schema_migration(&texts[i], file, &others).map_err(|ds| {
            let module = Some(file.module.text.clone());
            (module, ds.into_iter().map(|d| d.diag.message).collect())
        })?;
        out.push(m);
    }
    Ok((out, files))
}

/// Run directive `d` on `db`. Returns how its outcome differs from what it states.
pub fn directive<R: Runtime>(db: &Database<R>, d: &Directive) -> Result<(), Difference> {
    match d.kind() {
        Kind::Schema => unreachable!("handled by the caller"),
        Kind::Run { rows } => ran(db, d, rows.as_deref()),
        Kind::Error { reason, fields } => match ended(db, d.line(), d.body())? {
            Ended::Succeeded => Err(differ(
                d.line(),
                format!("succeeds, not refused with {reason}"),
            )),
            Ended::Early(e) => Err(differ(
                d.line(),
                format!("a statement before the last is refused with {}", shown(&e)),
            )),
            Ended::Refused(e) => {
                let value = crate::refusal_text(&e);
                let got = value
                    .strip_prefix(&format!("{} {{ reason: ", ctor(&e)))
                    .and_then(|v| v.strip_suffix(" }"))
                    .unwrap_or(&value);
                let (r, message) = (name(&e), format!("refused with {got}"));
                if r != *reason {
                    let message = format!("refused with {}, not {reason}", shown(&e));
                    return Err(crate::refused(d.line(), message, &r, got));
                }
                crate::unlisted(fields, got).map_or(Ok(()), |m| {
                    Err(crate::refused(d.line(), format!("{message}: {m}"), &r, got))
                })
            }
        },
        Kind::Query {
            rowsort,
            list,
            rows,
        } => {
            if *list {
                return Err(differ(
                    d.line(),
                    "the engine runner cannot observe List result shape",
                ));
            }
            if parse_adhoc(d.body(), Options::default())
                .ok()
                .is_ok_and(|items| {
                    items
                        .iter()
                        .filter(|i| !matches!(i, AdhocItem::Temp(_)))
                        .count()
                        != 1
                })
            {
                return Err(differ(d.line(), "a query holds one statement"));
            }
            let got = if deferrable(d.body()) {
                let got = db.query_text(d.body(), &[], &CallOptions::default());
                noted_text(db, &got);
                got.map(|r| r.items)
            } else {
                let read_only = TxnOptions {
                    read_only: true,
                    ..TxnOptions::default()
                };
                let mut t = begin(db, d.line(), &read_only)?;
                let got = t.query_text(d.body(), &[], &TxnCallOptions::default());
                noted_in(&t, &got);
                rolled_back(t, d.line())?;
                got
            };
            let mut results = got.map_err(|e| refusal_of(d.line(), &e))?;
            match results.len() {
                0 => compare(
                    d.line(),
                    &Form::of(&db.schema(), &Ty::Unit),
                    false,
                    vec![Value::record(Vec::new())],
                    *rowsort,
                    rows,
                ),
                1 => {
                    let got = results.remove(0);
                    let (form, ordered) = (got.form().clone(), got.ordered());
                    let vals = values(got)
                        .map_err(|e| differ(d.line(), format!("a row fails: {}", shown(&e))))?;
                    compare(d.line(), &form, ordered, vals, *rowsort, rows)
                }
                _ => Err(differ(d.line(), "a query holds one statement")),
            }
        }
    }
}

/// Run the statements of `d` on `db`. Returns how the value of the last differs from `rows`,
/// when they are stated.
fn ran<R: Runtime>(
    db: &Database<R>,
    d: &Directive,
    rows: Option<&[String]>,
) -> Result<(), Difference> {
    let got = db.query_text(d.body(), &[], &CallOptions::default());
    noted_text(db, &got);
    let mut got = got.map_err(|e| refusal_of(d.line(), &e))?;
    let Some(rows) = rows else {
        return Ok(());
    };
    let (form, ordered, vals) = match got.items.pop() {
        None => (
            Form::of(&db.schema(), &Ty::Unit),
            false,
            vec![Value::record(Vec::new())],
        ),
        Some(last) => (
            last.form().clone(),
            last.ordered(),
            values(last).map_err(|e| differ(d.line(), format!("a row fails: {}", shown(&e))))?,
        ),
    };
    compare(d.line(), &form, ordered, vals, false, rows)
}

/// Returns whether `body` is one `read_only deferrable` block, which writes nothing and does not
/// run inside an interactive transaction.
pub(crate) fn deferrable(body: &str) -> bool {
    parse_adhoc(body, Options::default())
        .ok()
        .is_ok_and(|items| match items.as_slice() {
            [AdhocItem::Transact(b)] => b
                .options
                .contains(&TxnOption::ReadOnly { deferrable: true }),
            _ => false,
        })
}

fn begin<'a, R: Runtime>(
    db: &'a Database<R>,
    line: usize,
    opts: &TxnOptions,
) -> Result<AdHocTransaction<'a, R>, Difference> {
    let got = db.begin(opts);
    noted_begin(&got);
    got.map_err(|e| differ(line, format!("no transaction begins: {}", shown(&e))))
}

fn rolled_back<R: Runtime>(t: AdHocTransaction<'_, R>, line: usize) -> Result<(), Difference> {
    let got = t.rollback();
    noted_end("Rollback", &got);
    got.map_err(|e| differ(line, format!("the rollback fails: {}", shown(&e))))
}

fn values(rows: DynRows) -> Result<Vec<Value>, Error> {
    rows.collect()
}

/// Run the statements of `body` in one transaction of `db` and roll it back.
///
/// Returns how they ended, or how the transaction failed, as the difference of the directive on
/// `line`.
pub fn ended<R: Runtime>(db: &Database<R>, line: usize, body: &str) -> Result<Ended, Difference> {
    let mut t = begin(db, line, &TxnOptions::default())?;
    let ended = refusal(&mut t, body);
    rolled_back(t, line)?;
    Ok(ended)
}

/// How the statements of an `error` directive ended.
#[derive(Debug)]
pub enum Ended {
    Succeeded,
    /// A statement before the last is refused.
    Early(Error),
    /// The last statement, or the text as a whole, is refused.
    Refused(Error),
}

/// Run the statements of `body` in `t`: every statement but the last as one call, then the
/// last.
///
/// Text refused as `Invalid` before its last statement counts as text refused as a whole.
fn refusal<R: Runtime>(t: &mut AdHocTransaction<'_, R>, body: &str) -> Ended {
    let mut call = |text: &str| {
        let got = t.query_text(text, &[], &TxnCallOptions::default());
        noted_in(t, &got);
        got
    };
    let (prefix, last) = match last_start(body) {
        Some(at) => body.split_at(at),
        None => ("", body),
    };
    if !prefix.trim().is_empty()
        && let Err(e) = call(prefix)
    {
        return if name(&e) == "Invalid" {
            Ended::Refused(e)
        } else {
            Ended::Early(e)
        };
    }
    match call(last) {
        Ok(_) => Ended::Succeeded,
        Err(e) => Ended::Refused(e),
    }
}

/// Returns the offset of the line the last item of ad hoc text `body` starts on, when the text
/// parses and that item is a query, a write or a `transact` block.
pub(crate) fn last_start(body: &str) -> Option<usize> {
    let items = parse_adhoc(body, Options::default()).ok().ok()?;
    let start = match items.last()? {
        AdhocItem::Expr(e) => e.span.start,
        AdhocItem::Write(w) => w.span.start,
        AdhocItem::Transact(b) => b.span.start,
        _ => return None,
    } as usize;
    Some(body[..start].rfind('\n').map_or(0, |n| n + 1))
}

/// Compare result `got`, printed at `form`, with the expected `rows` of the directive on `line`
/// as printed text: in order when `ordered`, the engine stating that the rows come in the order
/// of an `order by`, and otherwise, or under `rowsort`, as a multiset.
pub fn compare(
    line: usize,
    form: &Form,
    ordered: bool,
    got: Vec<Value>,
    rowsort: bool,
    rows: &[String],
) -> Result<(), Difference> {
    let printed = match got
        .iter()
        .map(|v| textual::print(v, form))
        .collect::<Result<Vec<_>, _>>()
    {
        Ok(p) => p,
        Err(e) => {
            return Err(differ(
                line,
                format!("a result row does not print: {}", e.message),
            ));
        }
    };
    let mut want = Vec::new();
    for (i, r) in rows.iter().enumerate() {
        match textual::parse::<Value>(r, form) {
            Ok(v) => want.push(v),
            Err(e) => {
                return Err(differ(
                    line,
                    format!(
                        "expected row {} `{r}` does not read: {e}; got [{}]",
                        i + 1,
                        printed.join(", ")
                    ),
                ));
            }
        }
    }
    if let Some(d) = repeated(line, &want) {
        return Err(d);
    }
    let same = if rowsort || !ordered {
        let (mut a, mut b) = (printed.clone(), rows.to_vec());
        a.sort();
        b.sort();
        a == b
    } else {
        printed == rows
    };
    if same {
        Ok(())
    } else {
        let message = format!("got [{}]", printed.join(", "));
        Err(differ_got(line, message, Got::Rows(printed)))
    }
}

fn refusal_of(line: usize, e: &Error) -> Difference {
    crate::refused(
        line,
        format!("refused with {}", shown(e)),
        &name(e),
        &e.to_string(),
    )
}

/// Returns the reason constructor `e` is refused with.
pub(crate) fn name(e: &Error) -> String {
    let reason = match e {
        Error::Retry { reason } => format!("{reason:?}"),
        Error::Rejected { reason } => format!("{reason:?}"),
        Error::Fatal { reason } => format!("{reason:?}"),
    };
    reason
        .split(|c: char| !c.is_alphanumeric())
        .next()
        .unwrap_or_default()
        .to_owned()
}

/// Returns the constructor of error `e`.
fn ctor(e: &Error) -> &'static str {
    match e {
        Error::Retry { .. } => "Retry",
        Error::Rejected { .. } => "Rejected",
        Error::Fatal { .. } => "Fatal",
    }
}

fn shown(e: &Error) -> String {
    format!("{}: {e}", name(e))
}
