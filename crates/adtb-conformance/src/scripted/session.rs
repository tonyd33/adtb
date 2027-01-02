//! Run the steps of an engine script on the simulator, one process per open.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::panic::{self, AssertUnwindSafe};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};

use adtb::testing::{Knobs, Limits};
use adtb::version_hash;
use adtb::{
    CallOptions, CreateOptions, Database, Error, HostFns, Log, OpenError, OpenOptions,
    Registration, Value,
};
use adtb_lang::check::Compiled;
use adtb_lang::evolve::Source;
use adtb_lang::limit::{self, Spend};
use adtb_lang::parse::{Options, parse_migration};
use adtb_lang::textual::{Form, print};
use adtb_lang::types::Base;
use adtb_sim::{Config, Outcome, Sim, SimRuntime};
use adtb_simkit::open::options;
use adtb_testkit::common::sleep;
use serde_json::Value as Json;

use crate::engine::{self, Ended};
use crate::{Compared, Difference, Directive, Found, Got, Kind, Rewrite, panic_message};

use super::Knob;
use super::clock;
use super::fault;
use super::parity::{Around, Parity, shows, unformed};
use super::read;
use super::role::{self, Handles, OWNER, called};
use super::shown;
use super::txn::{self, Txns};
use super::{Act, Head, Step, Until, checked, plan, task, wire};
use crate::parity::{self, Run, Tally};
use crate::trace;

const FILE: &str = "app.adt";

pub(super) fn text(s: &str) -> String {
    print(&Value::text(s), &Form::Base(Base::Text)).expect("text prints")
}

/// Returns open refusal `e` in textual syntax, or the difference naming a refusal that has none.
pub(super) fn open_value(e: &OpenError) -> Result<String, String> {
    let field =
        |name: &str, field: &str, value: &str| Ok(format!("{name} {{ {field}: {} }}", text(value)));
    match e {
        OpenError::AlreadyOpen => Ok("AlreadyOpen".into()),
        OpenError::NotFound => Ok("NotFound".into()),
        OpenError::KeyRequired => Ok("KeyRequired".into()),
        OpenError::WrongKey => Ok("WrongKey".into()),
        OpenError::FormatTooNew { written_by } => field("FormatTooNew", "written_by", written_by),
        OpenError::FormatTooOld { format } => Ok(format!("FormatTooOld {{ format: {format} }}")),
        OpenError::Corrupt { detail } => field("Corrupt", "detail", detail),
        OpenError::Diverged { version } => Ok(format!("Diverged {{ version: {version} }}")),
        OpenError::MigrationRefused { version, reason } => Ok(format!(
            "MigrationRefused {{ version: {version}, reason: {} }}",
            crate::refusal_text(reason)
        )),
        OpenError::RegistrationRefused { bundle, reason } => Ok(format!(
            "RegistrationRefused {{ bundle: {}, reason: {} }}",
            text(bundle),
            crate::refusal_text(reason)
        )),
        OpenError::HostFnMissing { name } => field("HostFnMissing", "name", name),
        OpenError::HostFnMismatch { name } => field("HostFnMismatch", "name", name),
        OpenError::DowngradeRefused { cause } => field("DowngradeRefused", "cause", cause),
        OpenError::PastLimits { object } => field("PastLimits", "object", object),
        OpenError::NotAdmitted { detail } => field("NotAdmitted", "detail", detail),
        OpenError::Locked { .. } => {
            Err("the open is refused with `Locked`, which has no textual value".into())
        }
        OpenError::Io(e) => Ok(format!(
            "Io {{ kind: {}, detail: {} }}",
            text(&format!("{:?}", e.kind())),
            text(&e.to_string())
        )),
    }
}

pub(super) struct Differs {
    at: String,
    line: Option<usize>,
    /// Whether the step compares its rows as a multiset.
    rowsort: bool,
    message: String,
    values: Option<Box<Compared<String>>>,
    rows: Option<Box<Compared<Vec<String>>>>,
    rewrite: Option<Box<Rewrite>>,
}

impl Differs {
    pub(super) fn at(step: &Step, message: impl Into<String>) -> Differs {
        let mut at = format!("{}:{}", step.at, step.line);
        if let Some((file, line)) = &step.via {
            write!(at, " (via {file}:{line})").expect("a string takes text");
        }
        Differs {
            at,
            line: step.via.is_none().then_some(step.line),
            rowsort: matches!(
                step.head,
                Head::Query { rowsort: true }
                    | Head::Command { rowsort: true }
                    | Head::Call { rowsort: true, .. }
            ),
            message: message.into(),
            values: None,
            rows: None,
            rewrite: None,
        }
    }

    pub(super) fn values(mut self, expected: String, actual: String) -> Differs {
        self.values = Some(Box::new(Compared { expected, actual }));
        self
    }

    /// Returns the difference of refusal `got` from refusal `want`, the one the step states, which
    /// an update of refusals writes `got` in place of.
    pub(super) fn refusal(mut self, want: String, got: String) -> Differs {
        let rewrite = Rewrite::Refusal {
            want: want.clone(),
            got: got.clone(),
        };
        self.rewrite = Some(Box::new(rewrite));
        self.values(want, got)
    }

    /// Returns the difference of a plan from the document a step states, `expected` where it
    /// differs from `actual`; an update of plans writes `fixed`, the document that matches it, as
    /// the step's one row.
    pub(super) fn plan(
        mut self,
        expected: String,
        actual: String,
        fixed: Option<&Json>,
    ) -> Differs {
        self.rewrite = fixed.map(|doc| Box::new(Rewrite::Rows(vec![doc.to_string()])));
        self.values(expected, actual)
    }

    pub(super) fn rows(mut self, expected: &[String], actual: &[String]) -> Differs {
        let values = Compared {
            expected: listed(Ok(expected.to_vec())),
            actual: listed(Ok(actual.to_vec())),
        };
        self.values = Some(Box::new(values));
        let (mut expected, mut actual) = (expected.to_vec(), actual.to_vec());
        if self.rowsort {
            expected.sort();
            actual.sort();
        }
        self.rows = Some(Box::new(Compared { expected, actual }));
        self
    }

    fn found(&self) -> Found {
        Found {
            line: self.line,
            head: format!("{}: {}", self.at, self.message),
            values: self.values.as_deref().cloned(),
            rows: self.rows.as_deref().cloned(),
            rewrite: self.rewrite.as_deref().cloned(),
        }
    }
}

/// The version hash of each pinned log this process hashed, by its texts.
static HASHED: Mutex<BTreeMap<Vec<String>, Result<String, String>>> = Mutex::new(BTreeMap::new());

/// Returns the version hash of `migrations` as 64 hex digits, or why it has none.
pub(super) fn hash(migrations: &[String]) -> Result<String, String> {
    let hashed = || HASHED.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(h) = hashed().get(migrations) {
        return h.clone();
    }
    let h = replayed_hash(migrations);
    hashed().insert(migrations.to_vec(), h.clone());
    h
}

fn replayed_hash(migrations: &[String]) -> Result<String, String> {
    let mut source = Source::default();
    for (v, text) in (1..).zip(migrations) {
        let file = parse_migration(text, Options::default())
            .ok()
            .map_err(|_| format!("migration {v} of the pin does not parse"))?;
        source = source
            .migrate(&file, text)
            .map_err(|_| format!("migration {v} of the pin does not apply"))?;
    }
    source
        .schema()
        .map_err(|_| "the pinned schema does not build")?;
    Ok(version_hash(&source)
        .map_err(|ds| format!("the pinned log does not resolve: {ds:?}"))?
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect())
}

/// Returns `text` with the hash of the first N migrations of `log` after each `pins N` that
/// states none.
fn pinned(text: &str, log: &[String]) -> Result<String, String> {
    let mut parts = text.split("pins ");
    let mut out = parts.next().unwrap_or_default().to_owned();
    for part in parts {
        let digits = part
            .find(|c: char| !c.is_ascii_digit())
            .unwrap_or(part.len());
        out.push_str("pins ");
        out.push_str(&part[..digits]);
        if let Ok(n) = part[..digits].parse::<usize>()
            && !part[digits..].starts_with(" (")
        {
            let past = || format!("`pins {n}` is past the log's {} migrations", log.len());
            write!(out, " ({})", hash(log.get(..n).ok_or_else(past)?)?)
                .expect("a string takes text");
        }
        out.push_str(&part[digits..]);
    }
    Ok(out)
}

/// Returns `text` with the position or id each `$NAME` names, in textual syntax.
fn placed(text: &str, positions: &BTreeMap<String, String>) -> Result<String, String> {
    let mut parts = text.split('$');
    let mut out = parts.next().unwrap_or_default().to_owned();
    for part in parts {
        let end = part.find(|c: char| !c.is_alphanumeric() && c != '_');
        let (name, rest) = part.split_at(end.unwrap_or(part.len()));
        let p = positions.get(name);
        out.push_str(p.ok_or_else(|| format!("`${name}` names no position or id"))?);
        out.push_str(rest);
    }
    Ok(out)
}

/// Returns the bundle file of `header` and `body`, each `pins N` stating no hash given that of
/// the first N migrations of `log`.
fn bundle_file(header: &str, body: &str, log: &[String]) -> Result<String, String> {
    let body = pinned(body, log)?;
    Ok(match header {
        "" => body,
        _ => format!("bundle {}\n{body}", pinned(header, log)?),
    })
}

pub(super) fn refused(e: &Error) -> String {
    crate::refusal_text(e)
}

pub(super) fn rejected(reason: &str) -> String {
    format!("Rejected {{ reason: {reason} }}")
}

/// Compare outcome `got` with `want`, a refusal, else the step's rows.
pub(super) fn compare(
    step: &Step,
    want: Option<&str>,
    got: Result<Vec<String>, String>,
) -> Result<(), Differs> {
    settled(step, want.map(rejected), got, "the outcome differs")
}

/// Compare outcome `got` with `want`, a refusal in textual syntax, else the step's rows.
pub(super) fn settled(
    step: &Step,
    want: Option<String>,
    got: Result<Vec<String>, String>,
    what: &str,
) -> Result<(), Differs> {
    let want = want.map_or_else(|| Ok(step.rows.clone()), Err);
    if got == want {
        return Ok(());
    }
    let differs = Differs::at(step, what);
    Err(match (want, got) {
        (Ok(expected), Ok(actual)) => differs.rows(&expected, &actual),
        (Err(want), Err(got)) => differs.refusal(want, got),
        (want, got) => differs.values(listed(want), listed(got)),
    })
}

pub(super) fn listed(r: Result<Vec<String>, String>) -> String {
    r.map_or_else(|e| e, |rows| format!("[{}]", rows.join(", ")))
}

/// What a `call` step ended with.
pub(super) enum Answer {
    Bound,
    /// The form of the rows, whether they come in the order of an `order by`, and the rows.
    Rows(Form, bool, Vec<Value>),
    /// Refused at the bind or the submit.
    Refused(String),
    /// Admitted through a role's binding, and failed when it completed.
    Failed(String),
}

/// Returns the difference of a step whose rows `d` states differ.
fn rows_differ(step: &Step, d: Difference) -> Differs {
    match d.got {
        Some(Got::Rows(rows)) => Differs::at(step, "the rows differ").rows(&step.rows, &rows),
        _ => Differs::at(step, d.message),
    }
}

/// Compare the rows of a call with the step's as [`engine::compare`] does.
pub(super) fn call_rows(
    step: &Step,
    form: &Form,
    ordered: bool,
    got: Vec<Value>,
    rowsort: bool,
) -> Result<(), Differs> {
    engine::compare(step.line, form, ordered, got, rowsort, &step.rows)
        .map_err(|d| rows_differ(step, d))
}

/// Returns the values the queries of the step's body evaluate to, one per line.
pub(super) fn arguments(db: &Database<SimRuntime>, step: &Step) -> Result<Vec<Value>, Differs> {
    let mut args = Vec::new();
    for line in step.body.lines() {
        let mut got = db
            .query_text(line, &[], &CallOptions::default())
            .map_err(|e| {
                Differs::at(
                    step,
                    format!("argument `{line}` is refused: {}", refused(&e)),
                )
            })?;
        let (1, Some((Some(Ok(value)), None))) = (
            got.items.len(),
            got.items.pop().map(|mut r| (r.next(), r.next())),
        ) else {
            let shown = format!("argument `{line}` is no one value");
            return Err(Differs::at(step, shown));
        };
        args.push(value);
    }
    Ok(args)
}

/// Returns `message` with the line of the position it starts with, `LINE:COLUMN: `, counted
/// `skip` lines later.
fn shifted(message: &str, skip: usize) -> String {
    let at = message
        .split_once(':')
        .and_then(|(l, rest)| Some((l.parse::<usize>().ok()?, rest)));
    match at {
        Some((line, rest)) if line > skip => format!("{}:{rest}", line - skip),
        _ => message.to_owned(),
    }
}

/// Returns whether a step of `head` ends the process before it: an open, or a step that runs
/// with the database closed.
pub(super) fn starts_process(head: &Head) -> bool {
    matches!(
        head,
        Head::Migrate { .. }
            | Head::Reopen { .. }
            | Head::Schema { .. }
            | Head::Probe(fault::Probed::Files(_))
            | Head::Files(_)
    )
}

/// The threads of an open no `option workers` sets.
const WORKERS: usize = 4;

struct Script {
    steps: Vec<Step>,
    next: usize,
    log: Vec<String>,
    options: OpenOptions,
    bundles: Vec<Step>,
    handles: Handles,
    tasks: task::Tasks,
    /// The position each `commit NAME position P` took, by P, and the id of each `begin NAME id
    /// I`, by I, in textual syntax.
    positions: BTreeMap<String, String>,
    clock: clock::Clock,
    faults: fault::State,
    out: Vec<Differs>,
    /// The runtime of the process running, which a sleeping host function waits in.
    running: role::Running,
    /// The parity run this is, if any.
    parity: Option<Parity>,
}

/// The open of one process: the log it states, the refusal it expects, and whether a stored log
/// replays.
struct Opening {
    log: Vec<String>,
    refused: Option<String>,
    stored: bool,
    reading: bool,
}

impl Script {
    /// Run one process: the open the next step states, then each step up to the next open.
    /// A next step that sets an option or needs an open database runs alone.
    fn session(&mut self, rt: &SimRuntime) {
        let first = self.steps[self.next].clone();
        self.next += 1;
        rt.disarm();
        self.faults.start(rt);
        if self.parity.is_some() {
            rt.take_in(Path::new("."), &|_| false);
        }
        *self.running.lock().unwrap_or_else(PoisonError::into_inner) = Some(rt.clone());
        self.handles = Handles::default();
        self.tasks = task::Tasks::default();
        let Some(Opening {
            log,
            refused,
            stored,
            reading,
        }) = self.opening(rt, &first)
        else {
            return;
        };
        let pages = self.faults.take_armed();
        if !pages.is_empty() && !matches!(first.head, Head::Migrate { .. }) {
            self.out
                .push(Differs::at(&first, "the armed damage meets no `migrate`"));
        }
        let options = OpenOptions {
            registrations: self.registrations(&log),
            create: if stored {
                Some(CreateOptions::replaying())
            } else {
                self.options.create.clone()
            },
            reads_unadmitted: reading,
            testing: self.options.testing.clone().with_migration_damage(pages),
            ..self.options.clone()
        };
        let opened = Database::open_in(
            rt.clone(),
            self.faults.file(),
            &Log::new(log.clone()),
            &options,
        );
        let db = match (opened, refused) {
            (Ok(db), want) => {
                self.log = log;
                if let Some(want) = want {
                    let open = Differs::at(&first, "the open succeeds");
                    self.out.push(open.values(want, "an open database".into()));
                }
                db
            }
            (Err(e), want) => {
                if let OpenError::MigrationRefused { version, .. } = e {
                    self.log = log;
                    self.log
                        .truncate(usize::try_from(version).expect("a version") - 1);
                }
                match open_value(&e) {
                    Err(unprintable) => self.out.push(Differs::at(&first, unprintable)),
                    Ok(got) => self.refused_as(&first, want.as_ref(), got),
                }
                return;
            }
        };
        if let Some(p) = &mut self.parity {
            p.opened(rt, &db);
            p.run.database = Some(self.faults.file().to_owned());
        }
        let closing = self.opened(rt, &db, &first);
        let unmet = self.faults.unmet_damage(db.testing());
        self.out.extend(unmet);
        if let Some(p) = &mut self.parity {
            p.closing(&db);
        }
        self.close(db, &first, closing);
        let unmet = self.faults.unmet();
        self.out.extend(unmet);
        if let Err(e) = self.faults.flip(rt) {
            self.out
                .push(Differs::at(&first, format!("the flip fails: {e}")));
        }
    }

    /// Returns the open `first` states, or `None` once it ran alone, or did not state one that can
    /// run.
    fn opening(&mut self, rt: &SimRuntime, first: &Step) -> Option<Opening> {
        match &first.head {
            Head::Migrate {
                at,
                refused,
                stored,
            } => {
                let mut log = self.log.clone();
                if let Some(v) = at
                    && v - 1 > log.len()
                {
                    self.out.push(Differs::at(
                        first,
                        format!("`at {v}` is past the log's {} migrations", log.len()),
                    ));
                    self.next = self.steps.len();
                    return None;
                }
                log.truncate(at.map_or(log.len(), |v| v - 1));
                log.extend(read::migrations(&first.body));
                Some(Opening {
                    log,
                    refused: refused.clone(),
                    stored: *stored,
                    reading: false,
                })
            }
            Head::Reopen { reading, refused } => Some(Opening {
                log: self.log.clone(),
                refused: refused.clone(),
                stored: false,
                reading: *reading,
            }),
            Head::Schema { fixture, refused } => {
                let fixture = fixture.as_deref().unwrap_or_default();
                let declared = format!("{fixture}{}", first.body);
                match engine::declared(&declared) {
                    Ok((log, files)) => {
                        let _spend = Spend::of_tokens(limit::tokens(&declared));
                        let built = checked::built(files);
                        let sound = built
                            .as_ref()
                            .map_err(Clone::clone)
                            .and_then(checked::sound);
                        self.out.extend(sound.err().map(|e| Differs::at(first, e)));
                        self.faults.schema_file(first.line);
                        if let (None, true, Ok(c)) = (refused, self.checked_only(), &built) {
                            self.log = log;
                            self.checked(c);
                            return None;
                        }
                        Some(Opening {
                            log,
                            refused: refused.clone(),
                            stored: false,
                            reading: false,
                        })
                    }
                    Err((module, ms)) => {
                        let before = |l: &&str| !l.starts_with("module ");
                        let skip = if first.body.starts_with("module ") {
                            0
                        } else {
                            fixture.lines().skip_while(before).count()
                        };
                        let ms: Vec<String> = ms
                            .into_iter()
                            .map(|m| {
                                if module.is_none() {
                                    shifted(&m, skip)
                                } else {
                                    m
                                }
                            })
                            .collect();
                        let got = format!("Invalid {{ detail: {} }}", text(&ms.join("\n")));
                        self.refused_as(first, refused.as_ref(), got);
                        None
                    }
                }
            }
            Head::QueryMemory(_)
            | Head::ExportRoots(_)
            | Head::FileRoots(_)
            | Head::FileRoot(_)
            | Head::Archive(_)
            | Head::Knob(..)
            | Head::Log
            | Head::Bundle { .. }
            | Head::Host(_)
            | Head::Loose(_) => {
                self.closed(rt, first);
                None
            }
            Head::Restore(_) | Head::Prove { .. } => {
                let done = self
                    .resolved(first.clone())
                    .and_then(|step| match &step.head {
                        Head::Restore(r) => self.faults.restore(rt, &self.options, &step, r),
                        Head::Prove { source, want } => {
                            fault::test_restore(rt, &self.options, &step, source, want)
                        }
                        _ => unreachable!("a resolved step keeps its head"),
                    });
                self.out.extend(done.err());
                None
            }
            Head::Probe(fault::Probed::Files(prefix)) => {
                self.out.extend(fault::probe_files(rt, first, prefix).err());
                None
            }
            Head::Files(edit) => {
                self.out.extend(fault::edit_files(rt, first, edit).err());
                None
            }
            Head::Fail(fail) => {
                self.out
                    .extend(self.faults.fail(rt, None, first, fail).err());
                None
            }
            Head::Heal => {
                let unmet = self.faults.heal(rt, first);
                self.out.extend(unmet);
                None
            }
            _ => {
                let message = "no database is open: `migrate` or `reopen` first";
                self.out.push(Differs::at(first, message));
                None
            }
        }
    }

    /// Run each step up to the next open or `close` against `db`, opened by `first`. Returns the
    /// `close` step it stopped at, if any.
    fn opened(&mut self, rt: &SimRuntime, db: &Database<SimRuntime>, first: &Step) -> Option<Step> {
        let mut txns = Txns::new();
        let mut closing = None;
        while let Some(step) = self.steps.get(self.next).cloned() {
            if starts_process(&step.head) {
                break;
            }
            self.next += 1;
            if matches!(step.head, Head::Close { .. }) {
                closing = Some(step);
                break;
            }
            let step = self.resolved(step);
            if let Err(d) = step.and_then(|step| self.step(rt, db, &mut txns, &step)) {
                self.out.push(d);
            }
        }
        for name in txns.into_keys() {
            let open = format!("transaction `{name}` is open at the next open");
            self.out.push(Differs::at(first, open));
        }
        closing
    }

    /// Close `db`, opened by `first`, comparing how it closes with the `close` step `closing`,
    /// or else with a close that succeeds.
    fn close(&mut self, db: Database<SimRuntime>, first: &Step, closing: Option<Step>) {
        let closed = db.close();
        let Some(step) = closing else {
            if let Err(e) = closed {
                let closed = format!("the database does not close: {}", crate::refusal_text(&e));
                self.out.push(Differs::at(first, closed));
            }
            return;
        };
        let compared = self.resolved(step).and_then(|step| {
            let Head::Close { error } = &step.head else {
                unreachable!("a resolved step keeps its head");
            };
            let got = closed.map(|()| Vec::new()).map_err(|e| refused(&e));
            settled(&step, error.clone(), got, "the close differs")
        });
        self.out.extend(compared.err());
    }

    /// Returns whether every step up to the next open is a `probe type`, `probe kernel` or `probe
    /// normal`, never in a setup run, whose steps end where the script's operations begin.
    fn checked_only(&self) -> bool {
        let setup = self.parity.as_ref().is_some_and(|p| p.setup.is_some());
        !setup
            && self.steps[self.next..]
                .iter()
                .take_while(|s| !starts_process(&s.head))
                .all(|s| matches!(s.head, Head::ProbeChecked(_)))
    }

    /// Run each `probe type`, `probe kernel` and `probe normal` step up to the next open against
    /// schema `c`, opening no database.
    fn checked(&mut self, c: &Compiled) {
        while let Some(step) = self.steps.get(self.next).cloned() {
            let Head::ProbeChecked(probe) = &step.head else {
                break;
            };
            self.next += 1;
            let compared = self.resolved(step.clone());
            let compared = compared.and_then(|s| checked::compare(c, &s, probe));
            self.out.extend(compared.err());
        }
    }

    /// Compare the refusal `got` of the open `step` states with `want`.
    fn refused_as(&mut self, step: &Step, want: Option<&String>, got: String) {
        match want.map(|w| self.faults.numbered(w)) {
            Some(want) if want == got => {}
            Some(want) => self
                .out
                .push(Differs::at(step, "the open is refused otherwise").refusal(want, got)),
            None => self
                .out
                .push(Differs::at(step, format!("the open is refused: {got}"))),
        }
    }

    /// Returns the registrations of the bundles stated since the last open, each bundle file that
    /// differs from its step a difference.
    fn registrations(&mut self, log: &[String]) -> Vec<Registration> {
        let mut out = Vec::new();
        let mut deployed = Vec::new();
        for step in std::mem::take(&mut self.bundles) {
            let (header, want) = match &step.head {
                Head::Bundle {
                    header, refused, ..
                } => (header, refused),
                Head::Loose(name) => {
                    out.push(Registration::new(name, step.body.clone()));
                    continue;
                }
                _ => unreachable!("only bundle and loose steps are pending"),
            };
            let got = bundle_file(header, &step.body, log).map(|text| {
                if let Some(p) = &mut self.parity {
                    p.registered(log, &text);
                }
                let reg = Registration::bundle(text.clone()).map_err(|e| refused(&e));
                if reg.is_ok() {
                    deployed.push(text);
                }
                reg
            });
            match got.map(|r| r.map(|reg| out.push(reg)).map(|()| Vec::new())) {
                Err(e) => self.out.push(Differs::at(&step, e)),
                Ok(got) => self.out.extend(compare(&step, want.as_deref(), got).err()),
            }
        }
        if let Some(p) = &mut self.parity {
            p.run.deployed = deployed;
        }
        out
    }

    /// Returns `step` with each `$NAME` in its body or in a value it compares a position, and each
    /// `pins N` in a body no bundle file takes a hash of the script's log.
    fn resolved(&self, mut step: Step) -> Result<Step, Differs> {
        let place = |text: &mut String| placed(text, &self.positions).map(|t| *text = t);
        let compare = |text: &mut String| {
            let t = placed(text, &self.positions)?;
            *text = self.clock.place(&t)?;
            Ok(())
        };
        let mut done = Ok(());
        for row in &mut step.rows {
            done = done.and_then(|()| compare(row));
        }
        if !matches!(self.clock, clock::Clock::Untokened) && clock::tokened(&step.body) {
            done = Err("a token in a body, which is input and never compared".to_owned());
        }
        if let Head::Restore(r) = &mut step.head
            && let Some(at) = r.at_mut()
        {
            done = done.and_then(|()| place(at));
        }
        if !matches!(step.head, Head::Bundle { .. } | Head::Loose(_) | Head::Log) {
            done = done.and_then(|()| place(&mut step.body));
            done = done.and_then(|()| pinned(&step.body, &self.log).map(|b| step.body = b));
        }
        if let Some(want) = compared(&mut step.head) {
            *want = self.faults.numbered(want);
        }
        if let Head::Task {
            act: Act::Observe(Until::Failed(want)),
            ..
        } = &mut step.head
        {
            *want = self.faults.numbered(want);
        }
        done = done.and_then(|()| compared(&mut step.head).map_or(Ok(()), compare));
        match done {
            Ok(()) => Ok(step),
            Err(e) => Err(Differs::at(&step, e)),
        }
    }

    /// Skip the steps a crash planted by `crash` left unrun, up to the next open, each a
    /// difference.
    fn crashed(&mut self, crash: &Step) {
        let mut unrun = 0;
        while let Some(step) = self.steps.get(self.next) {
            if starts_process(&step.head) {
                break;
            }
            unrun += 1;
            self.next += 1;
        }
        if unrun > 0 {
            let message = format!("steps after the crash do not run: {unrun}");
            self.out.push(Differs::at(crash, message));
        }
    }

    /// Run a step that needs no open database.
    fn closed(&mut self, rt: &SimRuntime, step: &Step) {
        match &step.head {
            Head::QueryMemory(bytes) => {
                self.options.query_memory = self.options.query_memory.with_budget(*bytes);
            }
            Head::Knob(knob, size) => set(&mut self.options, *knob, *size),
            Head::ExportRoots(paths) => {
                self.options.export_roots = paths.iter().map(PathBuf::from).collect();
            }
            Head::FileRoots(paths) => {
                self.options.file_roots = paths.iter().map(PathBuf::from).collect();
            }
            Head::FileRoot(path) => {
                crate::files::take_in(rt, Path::new(path));
                self.options.file_root = Some(PathBuf::from(path));
            }
            Head::Archive(path) => self.options.log_archive = path.as_ref().map(PathBuf::from),
            Head::Log => self.log.extend(read::migrations(&step.body)),
            Head::Bundle { .. } | Head::Loose(_) => self.bundles.push(step.clone()),
            Head::Host(names) if names.is_empty() => self.options.host_fns = HostFns::new(),
            Head::Host(names) => {
                let running = &self.running;
                names
                    .iter()
                    .for_each(|n| role::host(&mut self.options, n, running));
            }
            _ => unreachable!("session runs only these before an open"),
        }
    }

    fn step<'a>(
        &mut self,
        rt: &SimRuntime,
        db: &'a Database<SimRuntime>,
        txns: &mut Txns<'a>,
        step: &Step,
    ) -> Result<(), Differs> {
        if let Some(p) = &mut self.parity {
            let around = Around {
                log: &self.log,
                ahead: &self.steps[self.next..],
                all: &self.steps,
                positions: &mut self.positions,
            };
            if let Some(made) = p.step(rt, db, step, around) {
                return made;
            }
        }
        let formed = unformed(step, &self.steps).is_none();
        parity::at(formed.then_some(step.line));
        let made = self.made(rt, db, txns, step);
        parity::at(None);
        made
    }

    /// Make `step` in process, comparing its outcome with what it states.
    fn made<'a>(
        &mut self,
        rt: &SimRuntime,
        db: &'a Database<SimRuntime>,
        txns: &mut Txns<'a>,
        step: &Step,
    ) -> Result<(), Differs> {
        let conformance = |kind| Directive::new(step.line, kind, step.body.clone());
        match &step.head {
            Head::Seed(_)
            | Head::Use(_)
            | Head::Migrate { .. }
            | Head::Reopen { .. }
            | Head::Close { .. }
            | Head::Schema { .. }
            | Head::Files(_) => {
                unreachable!(
                    "read takes seeds and uses, and session takes opens, closes and file edits"
                )
            }
            Head::QueryMemory(_)
            | Head::ExportRoots(_)
            | Head::FileRoots(_)
            | Head::FileRoot(_)
            | Head::Archive(_)
            | Head::Knob(..)
            | Head::Log
            | Head::Bundle { .. }
            | Head::Host(_)
            | Head::Loose(_) => {
                self.closed(rt, step);
                Ok(())
            }
            Head::Begin { .. } | Head::Commit { .. } | Head::Rollback { .. } => {
                txn::ended(db, txns, step, &mut self.positions)
            }
            Head::Advance(d) => {
                sleep(rt, *d);
                Ok(())
            }
            Head::Call { rowsort, error, .. } => {
                let answer = called(rt, db, &mut self.handles, txns, step)?;
                answered(step, *rowsort, error.as_ref(), answer)
            }
            Head::Grant { revoke, error } => role::grant(db, step, *revoke, error.as_deref()),
            Head::Register { header, error, .. } => self.register(db, step, header, error.as_ref()),
            Head::Run | Head::Query { .. } | Head::Error(_) | Head::Failed(_)
                if step.role.is_some() =>
            {
                role::sent_step(step, role::sent(rt, db, step)?)
            }
            Head::Run | Head::Query { .. } | Head::Error(_)
                if step.txn.is_some() || step.assert.is_some() =>
            {
                role::sent_step(step, txn::texted(db, txns, step)?)
            }
            Head::Command { .. } => {
                let got = txn::texted(db, txns, step)?;
                let got = self
                    .faults
                    .renamed(db, got)
                    .map_err(|e| Differs::at(step, e))?;
                role::sent_step(step, got)
            }
            Head::Adhoc(_) | Head::Fatal(_) | Head::Retry(_) | Head::Plan | Head::ProbePlan => {
                role::sent_step(step, txn::texted(db, txns, step)?)
            }
            Head::Mark(_)
            | Head::Plant(_)
            | Head::Raw(..)
            | Head::Fault { .. }
            | Head::Edit { .. }
            | Head::Crash(_)
            | Head::Name(_)
            | Head::Probe(_) => self.faults.step(rt, db, step),
            Head::Restore(restore) => self.faults.restore(rt, &self.options, step, restore),
            Head::Fail(fail) => self.faults.fail(rt, Some(db), step, fail),
            Head::Heal => {
                let mut unmet = self.faults.heal(rt, step);
                let first = unmet.pop();
                self.out.extend(unmet);
                first.map_or(Ok(()), Err)
            }
            Head::Prove { source, want } => {
                fault::test_restore(rt, &self.options, step, source, want)
            }
            Head::ProbeChecks(name) => plan::checks(db, step, name),
            Head::ProbeWire => wire::result_type(db, step),
            Head::ProbeArrow => wire::arrow(db, step),
            Head::Task { name, act } => task::acted(rt, db, &mut self.tasks, step, name, act),
            Head::ProbeChecked(probe) => checked::held(db)
                .map_err(|e| Differs::at(step, e))
                .and_then(|c| checked::compare(&c, step, probe)),
            Head::ProbeLocks(name) => {
                let txn = txns
                    .get(name)
                    .ok_or_else(|| Differs::at(step, format!("no transaction `{name}` is open")))?;
                compare(step, None, Ok(db.testing().locks(txn)))
            }
            Head::Failed(_) => unreachable!("read gives `failed` an `as` prefix"),
            Head::DropRole { name, error } => {
                let got = db.role_authority().drop_role(name);
                compare(
                    step,
                    error.as_deref(),
                    got.map(|()| Vec::new()).map_err(|e| refused(&e)),
                )
            }
            Head::Role(name) => db.role_authority().create_role(name).map_err(|e| {
                Differs::at(
                    step,
                    format!("the role is refused: {}", crate::refusal_text(&e)),
                )
            }),
            Head::Run => engine::directive(db, &conformance(Kind::Run { rows: None }))
                .map_err(|d| Differs::at(step, d.message)),
            Head::Query { rowsort } => {
                let kind = Kind::Query {
                    rowsort: *rowsort,
                    list: false,
                    rows: step.rows.clone(),
                };
                engine::directive(db, &conformance(kind)).map_err(|d| rows_differ(step, d))
            }
            Head::Error(reason) => {
                let want = rejected(reason);
                match engine::ended(db, step.line, &step.body)
                    .map_err(|d| Differs::at(step, d.message))?
                {
                    Ended::Refused(e) if crate::refusal_text(&e) == want => Ok(()),
                    Ended::Refused(e) => Err(Differs::at(step, "refused otherwise")
                        .refusal(want, crate::refusal_text(&e))),
                    Ended::Succeeded => {
                        Err(Differs::at(step, "succeeds").values(want, "success".into()))
                    }
                    Ended::Early(e) => Err(Differs::at(
                        step,
                        format!(
                            "a statement before the last is refused with {}",
                            crate::refusal_text(&e)
                        ),
                    )),
                }
            }
        }
    }

    /// Register the bundle `step` states under `header`, comparing the outcome with `error`.
    fn register(
        &mut self,
        db: &Database<SimRuntime>,
        step: &Step,
        header: &str,
        error: Option<&String>,
    ) -> Result<(), Differs> {
        let text = bundle_file(header, &step.body, &self.log).map_err(|e| Differs::at(step, e))?;
        if let Some(p) = &mut self.parity {
            p.registered(&self.log, &text);
        }
        let authority = db.role_authority();
        let got = Registration::bundle(text).and_then(|reg| {
            let session = authority.session(step.role.as_deref().unwrap_or(OWNER))?;
            authority.register(&session, &reg)
        });
        let got = got.map(|_| Vec::new()).map_err(|e| refused(&e));
        settled(step, error.cloned(), got, "the outcome differs")
    }
}

/// Compare the answer of the call `step` makes with its rows, or with `error`.
fn answered(
    step: &Step,
    rowsort: bool,
    error: Option<&String>,
    answer: Answer,
) -> Result<(), Differs> {
    match answer {
        Answer::Rows(form, ordered, rows) if error.is_none() => {
            call_rows(step, &form, ordered, rows, rowsort)
        }
        Answer::Rows(form, _, rows) => {
            let shown = rows
                .iter()
                .map(|v| print(v, &form).unwrap_or_else(|e| e.message));
            settled(
                step,
                error.cloned(),
                Ok(shown.collect()),
                "the outcome differs",
            )
        }
        Answer::Bound => settled(step, error.cloned(), Ok(Vec::new()), "the outcome differs"),
        Answer::Refused(got) => settled(step, error.cloned(), Err(got), "the outcome differs"),
        Answer::Failed(got) => {
            let want = error
                .cloned()
                .unwrap_or_else(|| listed(Ok(step.rows.clone())));
            Err(Differs::at(step, "admitted, and fails at completion").values(want, got))
        }
    }
}

/// Run the script at `path` under the corpus `root`. Returns each directive that differs from
/// it, each instant it prints as its token.
///
/// A script that states a token runs twice: the first run learns the instants it prints from
/// what differs, each token standing for an instant no run prints.
pub fn run_file(root: &Path, path: &Path) -> Vec<Found> {
    checked_file(root, path, false, None).0
}

/// Run the script at `path` under the corpus `root` as [`run_file`] does. Returns each directive
/// that differs, and when `parity`, what comparing that run with a run sending each step with a
/// wire form through the client finds, writing its trace under `export` when one.
pub fn checked_file(
    root: &Path,
    path: &Path,
    parity: bool,
    export: Option<&Path>,
) -> (Vec<Found>, Option<Tally>) {
    let steps = match read::script(root, path) {
        Ok(s) => s,
        Err(e) => {
            let tally = Tally {
                differences: vec![(0, e.clone())],
                ..Tally::default()
            };
            return (vec![Found::at(None, e)], parity.then_some(tally));
        }
    };
    let tokened = steps.iter().any(|s| {
        let mut head = s.head.clone();
        let value = compared(&mut head).map(|v| v.clone());
        s.rows.iter().chain(&value).any(|t| clock::tokened(t))
    });
    let instants = tokened.then(|| {
        let learnt = run_steps(root, path, steps.clone(), clock::Clock::Learning, None).found;
        clock::ranked(&learnt.iter().map(Found::shown).collect::<Vec<_>>())
    });
    let clock = match &instants {
        Some(i) => clock::Clock::Ranked(i.clone()),
        None => clock::Clock::Untokened,
    };
    let ran = || run_steps(root, path, steps.clone(), clock, None);
    let (ran, noted) = if parity {
        parity::recorded(ran)
    } else {
        (ran(), Run::default())
    };
    let tally = parity.then(|| wire_parity(root, path, &steps, noted, ran.stopped, export));
    let Some(instants) = instants else {
        return (ran.found, tally);
    };
    let tokens = |t: &String| clock::shown(t, &instants);
    let all = |ts: &Vec<String>| ts.iter().map(tokens).collect::<Vec<_>>();
    let found = (ran.found.into_iter())
        .map(|f| Found {
            line: f.line,
            head: tokens(&f.head),
            values: f.values.map(
                |Compared {
                     expected: e,
                     actual: a,
                 }| Compared {
                    expected: tokens(&e),
                    actual: tokens(&a),
                },
            ),
            rows: f.rows.map(
                |Compared {
                     expected: e,
                     actual: a,
                 }| Compared {
                    expected: all(&e),
                    actual: all(&a),
                },
            ),
            rewrite: f.rewrite.map(|r| match r {
                Rewrite::Refusal { want, got } => Rewrite::Refusal {
                    want: tokens(&want),
                    got: tokens(&got),
                },
                Rewrite::Rows(rows) => Rewrite::Rows(all(&rows)),
            }),
        })
        .collect();
    (found, tally)
}

/// Returns what comparing `process`, the operations the in-process run of `steps` noted, ending
/// early as `stopped` says, with a run of them through the client finds.
fn wire_parity(
    root: &Path,
    path: &Path,
    steps: &[Step],
    mut process: Run,
    stopped: Option<String>,
    export: Option<&Path>,
) -> Tally {
    process.stopped = stopped;
    for step in steps {
        process.state(step.line, &step.body);
    }
    for kind in steps.iter().filter_map(|s| unformed(s, steps)) {
        process.skip(&kind);
    }
    let formed = steps
        .iter()
        .filter(|s| unformed(s, steps).is_none())
        .count();
    if process.observed.is_empty() {
        let alone = match (&process.stopped, formed) {
            (Some(why), _) => format!("the run in process stops: {why}"),
            (None, 0) => "no step has a wire form".into(),
            (None, n) => {
                let m = format!("{n} steps have a wire form, and the run in process notes none");
                return Tally {
                    differences: vec![(0, m)],
                    ..Tally::default()
                };
            }
        };
        return Tally {
            skipped: process.skipped,
            alone: Some(alone),
            ..Tally::default()
        };
    }
    if let Some(tally) = parity::cover::left_out(&process, steps.iter().flat_map(shows)) {
        return tally;
    }
    let cut = steps
        .iter()
        .position(|s| unformed(s, steps).is_some_and(|k| PHYSICAL.contains(&k.as_str())));
    let mut cut_at = None;
    if let Some(i) = cut {
        let line = steps[i].line;
        let before = process.observed.len();
        process.observed.retain(|o| o.line < line);
        if process.observed.len() < before {
            cut_at = unformed(&steps[i], steps).map(|k| (line, format!("after a {k} step")));
        }
    }
    let last = steps.iter().rposition(|s| unformed(s, steps).is_none());
    let ran = &steps[..cut.unwrap_or(steps.len()).min(last.map_or(0, |l| l + 1))];
    let wire = run_steps(
        root,
        path,
        ran.to_vec(),
        clock::Clock::Untokened,
        Some(Parity::default()),
    );
    let mut over = wire.parity.unwrap_or_default();
    if let Some(why) = wire.stopped {
        over.stopped.get_or_insert(why);
    }
    let mut t = parity::compared(&process, &over);
    if t.cut.is_none() {
        t.cut = cut_at;
    }
    if let Some(dir) = export {
        let (export, typed) = exported(root, path, steps, &process, &over, dir);
        t.export = Some(export);
        t.typed = typed;
    }
    t
}

/// Returns what the export of the trace of the script `steps` at `path` under `root` writes
/// under `dir`, from `process` and `wire`, its runs in process and over the wire.
fn exported(
    root: &Path,
    path: &Path,
    steps: &[Step],
    process: &Run,
    wire: &Run,
    dir: &Path,
) -> (parity::Export, usize) {
    let kinds: Vec<Option<String>> = steps.iter().map(|s| unformed(s, steps)).collect();
    let first = kinds
        .iter()
        .position(Option::is_none)
        .unwrap_or(steps.len());
    let unlisted = kinds[..first].iter().flatten();
    let setup = match unlisted
        .into_iter()
        .find(|k| !trace::SETUP.contains(&k.as_str()))
    {
        Some(k) => Err(format!("a {k} step in the setup")),
        None => Ok(()),
    };
    let mut left_out: BTreeMap<String, usize> = BTreeMap::new();
    let mut cut = None;
    for (s, k) in steps.iter().zip(&kinds).skip(first) {
        match k {
            Some(k) if trace::LEFT_OUT.contains(&k.as_str()) => {
                *left_out.entry(k.clone()).or_default() += 1;
            }
            Some(k) => {
                cut = Some((s.line, k.clone()));
                break;
            }
            None => {}
        }
    }
    let setup = setup.map(|()| {
        let at = Parity::setup(trace::setup_origin(dir), steps, wire);
        let setup = steps[..first].to_vec();
        let ran = run_steps(root, path, setup, clock::Clock::Untokened, Some(at));
        let mut run = ran.parity.unwrap_or_default();
        if let Some(why) = ran.stopped {
            run.stopped.get_or_insert(why);
        }
        run
    });
    let name = shown(root, path);
    let case = trace::Case {
        name: &name,
        process,
        wire,
        cut,
        left_out,
        setup,
    };
    trace::export(dir, &case)
}

/// The kinds of step that act on what lies elsewhere in the run over the wire: the database's
/// pages, its I/O and its processes, as its server writes audit rows the run in process does not,
/// and a session or call named by its key, as the run's own connections are sessions too. Past
/// the first, the runs are not compared.
const PHYSICAL: [&str; 8] = [
    "Mark",
    "Plant",
    "Raw",
    "Fault",
    "Edit",
    "Crash",
    "Fail",
    "stop by key",
];

/// Returns the value `head` compares an outcome with, besides the rows, if it states one.
fn compared(head: &mut Head) -> Option<&mut String> {
    match head {
        Head::Error(v)
        | Head::Close { error: Some(v) }
        | Head::Adhoc(v)
        | Head::Failed(v)
        | Head::Fatal(v)
        | Head::Retry(v)
        | Head::Call { error: Some(v), .. }
        | Head::Commit { error: Some(v), .. }
        | Head::Rollback { error: Some(v), .. } => Some(v),
        Head::Restore(r) => r.want_mut(),
        _ => None,
    }
}

/// Set `knob` of `options` to `size`, or to the runner's own with `None`.
fn set(options: &mut OpenOptions, knob: Knob, size: Option<usize>) {
    let testing = std::mem::take(&mut options.testing);
    options.testing = match knob {
        Knob::Workers => {
            options.workers = Some(size.unwrap_or(WORKERS));
            testing
        }
        Knob::PerQueryMemory => {
            options.query_memory = options.query_memory.with_per_query(size.map(|b| b as u64));
            testing
        }
        Knob::MorselRows => testing.with_morsel_rows(size),
        Knob::RangePages => testing.with_tasks(size, 0),
        Knob::SpillBytes => testing.with_spill_bytes(size),
        Knob::SegmentSize => match size {
            Some(bytes) => testing.with_segment_size(bytes as u64),
            None => testing,
        },
        Knob::FixRounds => {
            options.fix_rounds = size;
            testing
        }
        Knob::PageSize => {
            let create = options.create.take().unwrap_or_default();
            options.create = Some(match size {
                Some(bytes) => create.with_page_size(
                    u32::try_from(bytes).expect("a script states a page size of 32 bits"),
                ),
                None => CreateOptions::default(),
            });
            testing
        }
        Knob::LockTuples | Knob::LockPages | Knob::LockRanges | Knob::LockTotal => {
            let engine = Limits::default();
            let mut limits = testing.limits();
            let (at, default) = match knob {
                Knob::LockTuples => (&mut limits.tuples_per_page, engine.tuples_per_page),
                Knob::LockPages => (&mut limits.pages_per_heap, engine.pages_per_heap),
                Knob::LockRanges => (&mut limits.ranges_per_index, engine.ranges_per_index),
                _ => (&mut limits.total, engine.total),
            };
            *at = size.unwrap_or(default);
            testing.with_limits(limits)
        }
    };
}

/// How a run of a script ended.
struct Ran {
    /// Each directive that differs.
    found: Vec<Found>,
    /// What the wire run observed, for a wire run.
    parity: Option<Run>,
    /// Why the run stopped before its last step, when the engine panicked or the process crashed
    /// unplanned.
    stopped: Option<String>,
}

/// Run `steps`, the script at `path`, its tokens standing for what `clock` says, as the wire
/// run `parity` when one.
fn run_steps(
    root: &Path,
    path: &Path,
    mut steps: Vec<Step>,
    clock: clock::Clock,
    parity: Option<Parity>,
) -> Ran {
    let dir = root.join(path);
    let dir = dir.parent().unwrap_or(root);
    for step in &mut steps {
        if let Head::FileRoot(at) = &mut step.head {
            let root = dir.join(&*at);
            *at = root
                .canonicalize()
                .unwrap_or(root)
                .to_string_lossy()
                .into_owned();
        }
    }
    let (seed, start) = match steps.first().map(|s| &s.head) {
        Some(Head::Seed(n)) => (*n, 1),
        _ => (0, 0),
    };
    let mut script = Script {
        steps,
        next: start,
        log: Vec::new(),
        options: wired(
            OpenOptions {
                testing: Knobs::without_background_vacuum(),
                ..options(WORKERS)
            },
            parity.is_some(),
        ),
        bundles: Vec::new(),
        handles: Handles::default(),
        tasks: task::Tasks::default(),
        positions: BTreeMap::new(),
        clock,
        faults: fault::State::new(FILE),
        out: Vec::new(),
        running: role::Running::default(),
        parity,
    };
    let ran = panic::catch_unwind(AssertUnwindSafe(|| {
        let config = script
            .parity
            .as_ref()
            .map_or_else(Config::default, Parity::config);
        let mut sim = Sim::new(seed, config);
        while script.next < script.steps.len() {
            let outcome = sim.run(|rt| script.session(&rt));
            let unmet = script.faults.unmet();
            script.out.extend(unmet);
            match (outcome, script.faults.take_crash()) {
                (Outcome::Finished, None) => {}
                (Outcome::Finished, Some(step)) => {
                    let differs = Differs::at(&step, "the process does not crash");
                    script.out.push(differs);
                }
                (Outcome::Crashed, Some(step)) => {
                    let pending = script.faults.crashed();
                    script.out.extend(pending);
                    script.crashed(&step);
                }
                (Outcome::Crashed, None) => {
                    return Some(format!(
                        "{}: the simulated process crashes",
                        shown(root, path)
                    ));
                }
            }
        }
        script.out.extend(script.faults.unread());
        if let Some(p) = &mut script.parity {
            p.ended(&sim);
        }
        None
    }));
    let mut out: Vec<Found> = script.out.iter().map(Differs::found).collect();
    let unopened = |s| Differs::at(s, "no open registers the bundle").found();
    out.extend(script.bundles.iter().map(unopened));
    let stopped = match ran {
        Ok(stopped) => stopped,
        Err(p) => Some(format!(
            "{}: the engine panics: {}",
            shown(root, path),
            panic_message(&*p)
        )),
    };
    out.extend(stopped.iter().map(|s| Found::at(None, s.clone())));
    Ran {
        found: out,
        parity: script.parity.map(Parity::finished),
        stopped,
    }
}

/// Returns `options` as the wire run opens with them when `wire`: every path under the file root
/// in the file and export roots, so a session over the wire reads and writes what the in-process
/// API does.
fn wired(options: OpenOptions, wire: bool) -> OpenOptions {
    if !wire {
        return options;
    }
    OpenOptions {
        file_roots: vec![".".into()],
        export_roots: vec![".".into()],
        ..options
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_open_refusal_without_a_textual_value_is_a_difference() {
        assert_eq!(
            Err("the open is refused with `Locked`, which has no textual value".to_owned()),
            open_value(&OpenError::Locked { pid: Some(7) })
        );
    }
}
