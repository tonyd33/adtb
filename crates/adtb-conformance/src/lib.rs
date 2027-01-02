//! The conformance runner: reads test scripts and runs them against the reference interpreter
//! or the engine.
//!
//! A script is a sequence of directives. A directive line starts in the first column; its body
//! is the lines below it indented by two spaces. The rows of a `query`, and of a `run` that states
//! the value of its last statement, follow a `----` line, one per line, unindented, and end at a
//! blank line, a comment or the next directive. Each row must be the text its value prints as,
//! record fields in the order they print. Lines starting with `#` between directives are
//! comments.
//! Use `query list` to require a reference List result in exact order. The engine runner
//! reports this expectation as unobservable because its result interface exposes rows.

#![forbid(unsafe_code)]

#[cfg(any(test, feature = "test-heap-cap"))]
extern crate adtb_heap_cap as _;

pub mod engine;
pub mod files;
pub mod parity;
pub mod probe;
pub mod runner;
#[cfg(feature = "scripts")]
pub mod scripted;
#[cfg(feature = "scripts")]
mod trace;

use std::any::Any;
use std::collections::BTreeMap;
use std::fmt;
use std::path::Path;

use crate::files::Folder;
use adtb_lang::ast::SchemaFile;
use adtb_lang::check::{Compiled, check_adhoc, check_schema};
use adtb_lang::limit::{self, Spend};
use adtb_lang::parse::{Options, parse_adhoc, parse_schema};
use adtb_lang::schema::build;
use adtb_lang::span::FileId;
use adtb_lang::types::Ty;
use adtb_reference::{Abort, Database, Interpreter, Rejection, Supply, Value, textual};
use adtb_testkit::inhabit;
use adtb_testkit::script::{ReasonField, Unread};

pub use adtb_testkit::script::{Directive, Kind, Script, directive_words};
pub use engine::{migrations, run_engine, run_engine_in};

/// A directive whose outcome differs from its script, or a script the runner cannot read.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Difference {
    pub line: usize,
    pub message: String,
    /// What the directive's statement ended with, when it ran to a result or a refusal.
    pub got: Option<Got>,
}

/// How a `run` or `query` directive's statement ended where it differs from its script.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Got {
    /// A query's result, one row per element in the order the side returned them, each printed
    /// in the textual syntax.
    Rows(Vec<String>),
    /// A statement refused with the reason constructor `reason`.
    Refused { reason: String, detail: String },
}

impl fmt::Display for Difference {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "line {}: {}", self.line, self.message)
    }
}

/// What a directive expects and what it got.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Compared<T> {
    pub(crate) expected: T,
    pub(crate) actual: T,
}

/// A directive of a case file whose outcome differs, or a case that does not run, as the runner
/// reports it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Found {
    /// The line of the directive in the case file, `None` for the file as a whole or for a step
    /// a fixture brings in.
    line: Option<usize>,
    /// Where it differs and how, `FILE:LINE: MESSAGE`.
    head: String,
    /// What the directive expects and what it got, when it states one value.
    values: Option<Compared<String>>,
    /// The rows the directive expects and the rows it got, when it compares rows.
    rows: Option<Compared<Vec<String>>>,
    /// What an update of refusals and plans writes in the directive, when it can.
    rewrite: Option<Rewrite>,
}

/// What an update of refusals and plans writes in a directive that differs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Rewrite {
    /// The directive states refusal `want`, its line ending with the words of `want` an update
    /// replaces; `got` is the refusal it got, the same words around the replacement.
    Refusal { want: String, got: String },
    /// The rows after `----` an update writes.
    Rows(Vec<String>),
}

impl Found {
    /// Returns a difference that states no value.
    fn at(line: Option<usize>, head: String) -> Found {
        Found {
            line,
            head,
            values: None,
            rows: None,
            rewrite: None,
        }
    }

    /// Returns the difference as one text: its head, then what it expects and what it got.
    pub fn shown(&self) -> String {
        match &self.values {
            Some(Compared {
                expected: e,
                actual: a,
            }) => format!("{}\n  expected: {e}\n  actual:   {a}", self.head),
            None => self.head.clone(),
        }
    }
}

fn differ(line: usize, message: impl Into<String>) -> Difference {
    Difference {
        line,
        message: message.into(),
        got: None,
    }
}

fn differ_got(line: usize, message: String, got: Got) -> Difference {
    Difference {
        line,
        message,
        got: Some(got),
    }
}

fn refused(line: usize, message: String, reason: &str, detail: &str) -> Difference {
    let got = Got::Refused {
        reason: reason.to_owned(),
        detail: detail.to_owned(),
    };
    differ_got(line, message, got)
}

/// Returns the script the conformance file `text` holds.
pub fn parse(text: &str) -> Result<Script, Difference> {
    adtb_testkit::script::parse(text).map_err(unread)
}

/// Returns the difference of a script the reader cannot read.
fn unread(u: Unread) -> Difference {
    differ(u.line(), u.message())
}

/// The fixpoint round limit of a statement. The step at which a statement exceeds its limits is
/// free, so a low limit keeps an unbounded `fix` quick.
pub(crate) const FIX_ROUNDS: usize = 200;

struct Run {
    compiled: Compiled,
    db: Database,
    supply: Supply,
    files: Folder,
}

/// Run `script` against a fresh database of the reference interpreter. Returns every
/// directive whose outcome differs from the script. A file scan reads a relative path against
/// the working directory.
pub fn run_reference(script: &Script) -> Vec<Difference> {
    run_reference_in(script, Path::new(""))
}

/// Run `script` as [`run_reference`] does, a file scan reading a relative path against `dir`.
pub fn run_reference_in(script: &Script, dir: &Path) -> Vec<Difference> {
    let mut out = Vec::new();
    let mut state: Option<Run> = None;
    for (k, d) in script.directives().iter().enumerate() {
        if let Kind::Schema = d.kind() {
            if k != 0 {
                out.push(differ(d.line(), "`schema` is the first directive"));
                return out;
            }
            match schema(d.body(), dir) {
                Ok(s) => state = Some(s),
                Err(e) => {
                    out.push(differ(d.line(), format!("the schema is refused: {e}")));
                    return out;
                }
            }
            continue;
        }
        let st = match &mut state {
            Some(s) => s,
            None => match schema("", dir) {
                Ok(s) => state.insert(s),
                Err(e) => {
                    out.push(differ(d.line(), format!("the prelude is refused: {e}")));
                    return out;
                }
            },
        };
        if let Err(e) = st.directive(d) {
            out.push(e);
        }
    }
    out
}

/// Build the schema whose module files `body` holds, each starting with its `module` line, its
/// file scans reading under `dir`.
fn schema(body: &str, dir: &Path) -> Result<Run, String> {
    let mut files: Vec<(FileId, SchemaFile)> = Vec::new();
    for (i, text) in modules(body).iter().enumerate() {
        let file = parse_schema(text, Options::default())
            .ok()
            .map_err(|ds| messages(text, ds.iter().map(|d| (d.span.range().start, &d.message))))?;
        files.push((FileId::at(i), file));
    }
    let schema = build(&files).map_err(|ds| format!("{ds:?}"))?;
    let _spend = Spend::of_tokens(limit::tokens(body));
    let compiled = check_schema(schema).map_err(|ds| format!("{ds:?}"))?;
    Ok(Run {
        compiled,
        db: Database::new(),
        supply: Supply::default(),
        files: Folder(dir.to_owned()),
    })
}

/// Split `body` before each `module` line.
fn modules(body: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for line in body.lines() {
        if line.starts_with("module ") || out.is_empty() {
            out.push(String::new());
        }
        let cur = out.last_mut().expect("a module");
        cur.push_str(line);
        cur.push('\n');
    }
    out.retain(|m| !m.trim().is_empty());
    out
}

fn messages<'a>(text: &str, ds: impl Iterator<Item = (usize, &'a String)>) -> String {
    ds.map(|(at, m)| {
        let line = text[..at.min(text.len())].lines().count().max(1);
        format!("body line {line}: {m}")
    })
    .collect::<Vec<_>>()
    .join("; ")
}

/// How a statement ended: its result and type, or the reason constructor it was refused with.
enum Ended {
    Ok(Value, Ty),
    Refused(String, String),
}

impl Run {
    fn show(&self, v: &Value, ty: &Ty) -> String {
        textual::print(self.compiled.committed(), v, ty)
            .unwrap_or_else(|e| format!("a value that does not print: {e}"))
    }

    fn directive(&mut self, d: &Directive) -> Result<(), Difference> {
        match d.kind() {
            Kind::Schema => unreachable!("handled by the caller"),
            Kind::Run { rows } => {
                let (ended, _) = self.statements(d, true)?;
                for (i, ended) in ended.iter().enumerate() {
                    if let Ended::Refused(reason, detail) = ended {
                        let message =
                            format!("statement {} is refused with {reason}: {detail}", i + 1);
                        return Err(refused(d.line(), message, reason, detail));
                    }
                }
                match (rows, ended.last()) {
                    (Some(rows), Some(Ended::Ok(v, ty))) => {
                        self.compare(d.line(), v, ty, false, rows)
                    }
                    _ => Ok(()),
                }
            }
            Kind::Error { reason, fields } => {
                let before = self.db.clone();
                let outcome = self.statements(d, true);
                self.db = before;
                let (ended, total) = outcome?;
                if ended.len() < total {
                    let Some(Ended::Refused(r, detail)) = ended.last() else {
                        unreachable!("a run stops early only at a refusal")
                    };
                    return Err(differ(
                        d.line(),
                        format!(
                            "statement {} of {total} is refused with {r}: {detail}",
                            ended.len()
                        ),
                    ));
                }
                match ended.last() {
                    Some(Ended::Refused(r, detail)) if r == reason => {
                        match unlisted(fields, detail) {
                            None => Ok(()),
                            Some(m) => Err(refused(
                                d.line(),
                                format!("refused with {detail}: {m}"),
                                r,
                                detail,
                            )),
                        }
                    }
                    Some(Ended::Refused(r, detail)) => Err(refused(
                        d.line(),
                        format!("refused with {r}, not {reason}: {detail}"),
                        r,
                        detail,
                    )),
                    Some(Ended::Ok(v, ty)) => Err(differ(
                        d.line(),
                        format!(
                            "succeeds with {}, not refused with {reason}",
                            self.show(v, ty)
                        ),
                    )),
                    None => Err(differ(d.line(), "no statement")),
                }
            }
            Kind::Query {
                rowsort,
                list,
                rows,
            } => {
                let (ended, _) = self.statements(d, false)?;
                let [one] = ended.as_slice() else {
                    return Err(differ(d.line(), "a query holds one statement"));
                };
                match one {
                    Ended::Refused(r, detail) => Err(refused(
                        d.line(),
                        format!("refused with {r}: {detail}"),
                        r,
                        detail,
                    )),
                    Ended::Ok(v, _) if *list && !matches!(v, Value::List(_)) => {
                        Err(differ(d.line(), "expected a List result"))
                    }
                    Ended::Ok(v, ty) => self.compare(d.line(), v, ty, *rowsort, rows),
                }
            }
        }
    }

    /// Run the statements of `d` in order, stopping at the first refused, and keep the state of
    /// each that succeeds when `keep`. A result or a changed row outside its type differs. Returns
    /// how each ended and how many the text holds.
    fn statements(&mut self, d: &Directive, keep: bool) -> Result<(Vec<Ended>, usize), Difference> {
        let body = d.body();
        let items = match parse_adhoc(body, Options::default()).ok() {
            Ok(items) => items,
            Err(ds) => {
                let detail = messages(body, ds.iter().map(|d| (d.span.range().start, &d.message)));
                return Ok((vec![Ended::Refused("Invalid".into(), detail)], 1));
            }
        };
        let spend = Spend::of_tokens(limit::tokens(body));
        let checked = check_adhoc(&self.compiled, &items, &BTreeMap::new());
        drop(spend);
        let adhoc = match checked {
            Ok(a) => a,
            Err(ds) => {
                let detail = messages(body, ds.iter().map(|d| (d.span.range().start, &d.message)));
                return Ok((vec![Ended::Refused("Invalid".into(), detail)], 1));
            }
        };
        let schema = adhoc.schema(self.compiled.committed());
        let mut out = Vec::new();
        for &item in adhoc.items() {
            let ty = match adhoc.terms().ty(item) {
                Ty::Change => Ty::Unit,
                t => t.clone(),
            };
            let it = Interpreter::new(schema, self.compiled.program(), &self.db)
                .with_fix_limit(FIX_ROUNDS)
                .with_files(&self.files);
            match it.run(adhoc.terms(), item, &[], &mut self.supply) {
                Ok(o) => {
                    let changed = !o.change.inserted.is_empty() || !o.change.deleted.is_empty();
                    if changed && !keep {
                        return Err(differ(d.line(), "a query changes the database"));
                    }
                    let program = self.compiled.program();
                    let wrong = inhabit::outcome(schema, program, &self.db, &o, &ty);
                    if !wrong.is_empty() {
                        return Err(differ(
                            d.line(),
                            format!("outside its type: {}", wrong.join("; ")),
                        ));
                    }
                    if keep {
                        self.db = o.db;
                    }
                    out.push(Ended::Ok(o.result, ty));
                }
                Err(a) => {
                    let AbortReason { reason, detail } = refusal(a);
                    out.push(Ended::Refused(reason, detail));
                    break;
                }
            }
        }
        let declared = self.compiled.committed().relations.len();
        self.db.retain(|(r, _), _| (r.0 as usize) < declared);
        Ok((out, adhoc.items().len()))
    }

    fn compare(
        &self,
        line: usize,
        got: &Value,
        ty: &Ty,
        rowsort: bool,
        rows: &[String],
    ) -> Result<(), Difference> {
        let elem = match ty {
            Ty::Set(e) | Ty::NonEmpty(e) => (**e).clone(),
            _ => ty.clone(),
        };
        let mut want = Vec::new();
        for (i, r) in rows.iter().enumerate() {
            match textual::parse(self.compiled.committed(), r, &elem) {
                Ok(v) => want.push(v),
                Err(e) => {
                    return Err(differ(
                        line,
                        format!("expected row {} `{r}` does not read: {e}", i + 1),
                    ));
                }
            }
        }
        if let Some(d) = repeated(line, &want) {
            return Err(d);
        }
        let printed: Vec<String> = match got {
            Value::Set(s) => s.iter().map(|v| self.show(v, &elem)).collect(),
            Value::List(l) => l.iter().map(|v| self.show(v, &elem)).collect(),
            v => vec![self.show(v, ty)],
        };
        if printed == rows {
            return Ok(());
        }
        let shown = match got {
            Value::List(_) => format!("in order [{}]", printed.join(", ")),
            v => self.show(v, ty),
        };
        let (mut a, mut b) = (printed.clone(), rows.to_vec());
        a.sort();
        b.sort();
        let message = if a != b {
            format!("got {shown}")
        } else if rowsort {
            return Ok(());
        } else if matches!(got, Value::Set(_)) {
            format!("the rows are not in printed order; got {shown}; use `rowsort`")
        } else {
            format!("got {shown}")
        };
        Err(differ_got(line, message, Got::Rows(printed)))
    }
}

/// The refusal of an abort: its reason constructor and its detail.
struct AbortReason {
    reason: String,
    detail: String,
}

/// Returns the reason constructor an abort is refused with, and its detail: for a rejection or a
/// fault, the reason in textual syntax.
fn refusal(a: Abort) -> AbortReason {
    let t = |s: &str| shown_text(s);
    let (name, fields) = match a {
        Abort::Fault(f) => ("Faulted", format!("fault: {f:?}")),
        Abort::Limit(l) => {
            return AbortReason {
                reason: "StatementLimit".into(),
                detail: format!("{l:?}"),
            };
        }
        Abort::Reject(r) => match r {
            Rejection::Violated { constraint, report } => (
                "Violated",
                format!(
                    "constraint: {}, report: {} rows",
                    t(&constraint),
                    report.len()
                ),
            ),
            Rejection::KeyViolation { relation, key } => (
                "KeyViolation",
                format!("relation: {}, key: {}", t(&relation), t(&key)),
            ),
            Rejection::KeyChanged { relation } => {
                ("KeyChanged", format!("relation: {}", t(&relation)))
            }
            Rejection::NotOpen { ctor, stage } => (
                "NotOpen",
                format!("ctor: {}, stage: {}", t(&ctor), t(&format!("{stage:?}"))),
            ),
            Rejection::Invalid { detail } => ("Invalid", format!("detail: {}", t(&detail))),
            Rejection::UserError { message } => ("UserError", format!("message: {}", t(&message))),
            Rejection::BadInput {
                source,
                line,
                detail,
            }
            | Rejection::Unscanned {
                source,
                line,
                detail,
            } => (
                "BadInput",
                format!(
                    "source: {}, line: {line}, detail: {}",
                    t(&source),
                    t(&detail)
                ),
            ),
            Rejection::KeyTooLarge {
                relation,
                ctor,
                index,
                size,
                limit,
            } => (
                "KeyTooLarge",
                format!(
                    "relation: {}, ctor: {}, index: {}, size: {size}, limit: {limit}",
                    t(&relation),
                    t(&ctor),
                    t(&index)
                ),
            ),
        },
        Abort::NotYet(form) => {
            let detail = format!("the interpreter does not evaluate {form}");
            return AbortReason {
                reason: "NotYet".into(),
                detail,
            };
        }
        Abort::Internal(what) => {
            return AbortReason {
                reason: "Internal".into(),
                detail: what,
            };
        }
    };
    AbortReason {
        reason: name.into(),
        detail: format!("{name} {{ {fields} }}"),
    }
}

/// Returns text `s` in textual syntax.
/// Returns `e` as its value of the prelude sum `Error` in the textual syntax, on one line, the
/// report of a `Violated` shown as `N rows`, its number of rows.
pub(crate) fn refusal_text(e: &adtb::Error) -> String {
    match e {
        adtb::Error::Rejected {
            reason:
                adtb::RejectReason::Violated {
                    constraint,
                    report,
                    redacted,
                },
        } => format!(
            "Rejected {{ reason: Violated {{ constraint: {}, report: {} rows, redacted: \
             {redacted} }} }}",
            shown_text(constraint),
            report.rows().len()
        ),
        e => e.value(),
    }
}

fn shown_text(s: &str) -> String {
    let form = adtb_lang::textual::Form::Base(adtb_lang::types::Base::Text);
    adtb_lang::textual::print(&adtb::Value::text(s), &form).unwrap_or_default()
}

/// Returns how reason `got`, in textual syntax, differs from each field `want` lists, if it does.
pub(crate) fn unlisted(want: &[ReasonField], got: &str) -> Option<String> {
    let (_, fields) = adtb_testkit::script::reason(got).unwrap_or_default();
    want.iter().find_map(|ReasonField { name, value }| {
        match fields.iter().find(|f| f.name == *name) {
            Some(f) if f.value == *value => None,
            Some(f) => Some(format!("its {name} is {}, not {value}", f.value)),
            None => Some(format!("it has no field {name}")),
        }
    })
}

/// Returns the script error of an expected row that repeats an earlier one.
fn repeated<V: Ord>(line: usize, want: &[V]) -> Option<Difference> {
    let mut seen = BTreeMap::new();
    want.iter().enumerate().find_map(|(i, v)| {
        seen.insert(v, i).map(|first| {
            differ(
                line,
                format!(
                    "expected row {} repeats row {}; a result holds each row once",
                    i + 1,
                    first + 1
                ),
            )
        })
    })
}

/// Returns the message of a panic's payload, or the empty string when it holds none.
pub fn panic_message(payload: &(dyn Any + Send)) -> String {
    payload
        .downcast_ref::<String>()
        .cloned()
        .or_else(|| payload.downcast_ref::<&str>().map(ToString::to_string))
        .unwrap_or_default()
}

fn failed(message: String) -> Vec<Difference> {
    vec![Difference {
        line: 0,
        message,
        got: None,
    }]
}

/// Run `script` as [`run_reference_in`] does. Returns a panic of the interpreter as a
/// difference.
pub fn on_reference(script: &Script, dir: &Path) -> Vec<Difference> {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        run_reference_in(script, dir)
    }))
    .unwrap_or_else(|p| failed(format!("the reference panics: {}", panic_message(&*p))))
}

/// Run `script` as [`run_engine_in`] does, on the simulator with seed 0. Returns a panic of the
/// engine or a crash of the simulated process as a difference.
pub fn on_engine(script: &Script, dir: &Path) -> Vec<Difference> {
    match engine_ran(script, dir) {
        (found, None) => found,
        (_, Some(stopped)) => failed(stopped),
    }
}

/// Returns each difference [`on_engine`] finds, and why the run stopped short when the engine
/// panicked or the process crashed.
pub(crate) fn engine_ran(script: &Script, dir: &Path) -> (Vec<Difference>, Option<String>) {
    let mut found = Vec::new();
    let ran = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        adtb_sim::Sim::new(0, adtb_sim::Config::default()).run(|rt| {
            files::take_in(&rt, dir);
            found = run_engine_in(rt, script, dir);
        })
    }));
    match ran {
        Ok(adtb_sim::Outcome::Finished) => (found, None),
        Ok(adtb_sim::Outcome::Crashed) => (found, Some("the simulated process crashes".into())),
        Err(p) => {
            let stopped = format!("the engine panics: {}", panic_message(&*p));
            (found, Some(stopped))
        }
    }
}
