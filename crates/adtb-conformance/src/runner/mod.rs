//! Run the cases of a corpus and report each directive whose outcome differs from its case.
//!
//! A case is one file of directives, named by its path under its corpus without `.test`.
//! Conformance files run on the reference interpreter and on the engine over the simulator, engine
//! scripts on the engine over the simulator. A directive that compares rows shows them as a diff
//! of the expected rows against the rows it got, and an update writes the rows it got in place of
//! the expected ones. An update of everything also writes the refusal a directive got in place of
//! the one it states, and for a `plan` step the document it states with each member where the
//! plan differs replaced by the plan's.

mod child;
pub mod cli;
mod diff;
mod export;
mod parity;
mod update;

use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;

use adtb_testkit::profile;
use adtb_testkit::script::{Entry, ReasonField, case_name};

use crate::parity::cover::{Cover, covering};
use crate::parity::{Export, Tally};
use crate::{Compared, Difference, Directive, Found, Got, Kind, Rewrite, Script, parse};

pub use adtb_testkit::script::shown;

pub use child::{decode, encode};
#[cfg(feature = "scripts")]
pub(crate) use export::is_left;
pub use parity::{Counts as ParityCounts, listed_cases as parity_listed};
#[cfg(feature = "scripts")]
pub(crate) use parity::{ServeLine, serve_listed, serve_questions, slow, traced};

/// The directory of conformance files, relative to the workspace root.
pub const CONFORMANCE: &str = "conformance";
/// The directory of engine scripts, relative to the workspace root.
pub const SCRIPTS: &str = "crates/adtb-sim/scripts";

/// The variable naming the directory the suite writes each case's trace under, which
/// `cargo xtask check` sets.
const TRACES: &str = "ADTB_PARITY_TRACES";

/// The variable whose presence sends every engine script of the suite over the wire, which
/// `cargo xtask check --all` sets.
const EVERY: &str = "ADTB_PARITY_EVERY";

/// The directories of the scripts corpus that hold no case.
const NOT_AREAS: [&str; 2] = ["fixtures", "probes"];

/// The files at the root of the scripts corpus that are no script: the instructions of coding
/// agents.
const NOT_SCRIPTS: [&str; 2] = ["AGENTS.md", "CLAUDE.md"];

/// How the files of a corpus read and run.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Format {
    /// Conformance files, run on the reference and on the engine.
    Conformance,
    /// Engine scripts, run on the engine.
    Scripts,
}

/// A directory of case files of one format.
#[derive(Clone, Debug)]
pub struct Corpus {
    format: Format,
    root: PathBuf,
}

impl Corpus {
    pub fn new(format: Format, root: PathBuf) -> Corpus {
        Corpus { format, root }
    }
}

/// The sides a conformance case runs on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Sides {
    Both,
    Reference,
    Engine,
}

impl Sides {
    fn reference(self) -> bool {
        self != Sides::Engine
    }

    fn engine(self) -> bool {
        self != Sides::Reference
    }
}

/// What an update writes of each directive that differs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Update {
    /// The rows it got.
    Rows,
    /// The rows it got, the refusal it got in place of the one it states, and the plan document
    /// it got in place of each member it states where the plan differs.
    All,
}

/// How a run takes its cases and what it does with a difference.
#[derive(Clone, Debug)]
pub struct Options {
    sides: Sides,
    /// What an update writes in place of what each differing directive expects: the reference's
    /// outcome for a conformance file, never the engine's.
    update: Option<Update>,
    /// Run only the cases whose name holds this text.
    include: Option<String>,
    /// How many cases run at once.
    jobs: usize,
    /// Stop at the first case that fails, running one case at a time.
    fail_fast: bool,
    color: bool,
    /// The program that runs one case on the engine in a process of its own, as `PROGRAM
    /// engine-case [--script] ROOT FILE`; `None` runs it in this process.
    isolate: Option<PathBuf>,
    /// Run each case on the engine and through the client, and compare; and with `floor`, fail
    /// when a message of the parity table no case sent.
    parity: Option<Floor>,
    /// Write the trace of each case that passes under this directory, for a parity run.
    export: Option<PathBuf>,
    /// For a parity run, send over the wire only each engine script that shows in process what no
    /// script before it does.
    covering: bool,
}

/// Whether a parity run fails when a message of the parity table no case sent: asserted for a
/// run of every case and for the cases that send each between them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Floor {
    Asserted,
    Unasserted,
}

impl Options {
    /// Returns the options that run every case on `sides`, `jobs` at a time, in this process,
    /// without colour or update.
    pub fn new(sides: Sides, jobs: usize) -> Options {
        Options {
            sides,
            update: None,
            include: None,
            jobs,
            fail_fast: false,
            color: false,
            isolate: None,
            parity: None,
            export: None,
            covering: false,
        }
    }

    /// Returns the options that run each case on the engine, compare that run with one through
    /// the client, and fail as `floor` says.
    pub fn parity(self, floor: Floor) -> Options {
        Options {
            parity: Some(floor),
            ..self
        }
    }

    /// Returns the options the suite runs the cases of a corpus with: each on the engine and
    /// through the client, `jobs` at a time, its trace written under the directory
    /// `ADTB_PARITY_TRACES` names when it is set.
    ///
    /// # Panics
    ///
    /// When the variable names no absolute path.
    pub fn suite(jobs: usize) -> Options {
        let export = std::env::var_os(TRACES).map(PathBuf::from);
        if let Some(dir) = &export {
            assert!(
                dir.is_absolute(),
                "{TRACES} names {}, no absolute path",
                dir.display()
            );
        }
        Options {
            export,
            ..Options::new(Sides::Engine, jobs).parity(Floor::Unasserted)
        }
    }

    /// Returns the options that send through the client only each engine script that shows in
    /// process what no script before it in the run does; every one under the nextest profile
    /// `deep` or with `ADTB_PARITY_EVERY` set.
    pub fn covering(self) -> Options {
        Options {
            covering: std::env::var_os(EVERY).is_none() && !profile::is("deep"),
            ..self
        }
    }

    /// Returns whether `--include` selects `case`.
    fn includes(&self, case: &Case) -> bool {
        self.include
            .as_ref()
            .is_none_or(|include| case.name.contains(include.as_str()))
    }

    /// Returns the options that run each case on the engine in a process of `program`.
    pub fn isolated(self, program: PathBuf) -> Options {
        Options {
            isolate: Some(program),
            ..self
        }
    }
}

/// One case file of a corpus.
#[derive(Clone, Debug)]
pub struct Case {
    format: Format,
    root: PathBuf,
    path: PathBuf,
    /// The path under the root, without `.test`.
    name: String,
}

impl Case {
    pub fn path(&self) -> &Path {
        &self.path
    }
}

/// The cases a selection names, and each entry it meets that is no case where its format
/// admits none.
#[derive(Debug, Default)]
pub struct Selection {
    cases: Vec<Case>,
    problems: Vec<Found>,
}

impl Selection {
    pub fn cases(&self) -> &[Case] {
        &self.cases
    }

    pub fn problems(&self) -> &[Found] {
        &self.problems
    }

    /// Add the cases and problems of `other`.
    pub fn extend(&mut self, other: Selection) {
        self.cases.extend(other.cases);
        self.problems.extend(other.problems);
    }

    /// Returns the selection of every `parts`th case, in path order, from case `part`, with every
    /// problem.
    ///
    /// Preconditions:
    /// - `parts > 0`.
    pub fn part(self, part: usize, parts: usize) -> Selection {
        Selection {
            cases: self.cases.into_iter().skip(part).step_by(parts).collect(),
            problems: self.problems,
        }
    }
}

/// Returns the cases of `corpus` at `under`: the file `under` names, or each `.test` file below
/// the directory, sorted by path. In a conformance corpus any other file is passed over; in a
/// scripts corpus `fixtures`, `probes`, `AGENTS.md` and `CLAUDE.md` at its root are passed over
/// and any other file is a problem.
pub fn select(corpus: &Corpus, under: &Path) -> Selection {
    let mut out = Selection::default();
    if under.is_file() {
        out.cases.push(case(corpus, under.to_path_buf()));
        return out;
    }
    let mut files = Vec::new();
    walk(corpus, under, &mut files, &mut out.problems);
    files.sort();
    out.problems.sort_by(|a, b| a.head.cmp(&b.head));
    if files.is_empty() {
        out.problems.push(Found::at(
            None,
            format!("no cases under {}", shown(&corpus.root, under)),
        ));
    }
    out.cases = files.into_iter().map(|f| case(corpus, f)).collect();
    out
}

fn case(corpus: &Corpus, path: PathBuf) -> Case {
    Case {
        format: corpus.format,
        root: corpus.root.clone(),
        name: case_name(&corpus.root, &path),
        path,
    }
}

fn walk(corpus: &Corpus, dir: &Path, files: &mut Vec<PathBuf>, problems: &mut Vec<Found>) {
    let scripts = corpus.format == Format::Scripts;
    let at_root_in = |names: &[&str], path: &Path| {
        path.parent() == Some(corpus.root.as_path())
            && path
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| names.contains(&n))
    };
    let skip = |path: &Path| scripts && at_root_in(&NOT_AREAS, path);
    adtb_testkit::script::walk(dir, &skip, &mut |entry| match entry {
        Entry::Case(path) => files.push(path),
        Entry::Other(path) if scripts && !at_root_in(&NOT_SCRIPTS, &path) => {
            problems.push(Found::at(
                None,
                format!("{}: not a `.test` script", shown(&corpus.root, &path)),
            ));
        }
        Entry::Other(_) => {}
        Entry::Unread(dir, e) => problems.push(Found::at(
            None,
            format!("{}: {e}", shown(&corpus.root, &dir)),
        )),
    });
}

/// How one case ended.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Verdict {
    Passed,
    /// Each directive that differs had its rows written.
    Updated,
    Failed(Vec<Found>),
    /// `--include` does not select the case.
    Skipped,
}

/// How a run ended: each case's name and verdict in the order of the cases, then each problem of
/// the selection.
#[derive(Debug, Default)]
pub struct Report {
    cases: Vec<(String, Verdict)>,
    problems: Vec<Found>,
    /// Whether `fail_fast` stopped the run before its last case.
    stopped: bool,
    /// What the parity of the cases counted, for a parity run.
    parity: Option<ParityCounts>,
}

impl Report {
    fn count(&self, f: impl Fn(&Verdict) -> bool) -> usize {
        self.cases.iter().filter(|(_, v)| f(v)).count()
    }

    pub fn passed(&self) -> usize {
        self.count(|v| *v == Verdict::Passed)
    }

    pub fn updated(&self) -> usize {
        self.count(|v| *v == Verdict::Updated)
    }

    pub fn failed(&self) -> usize {
        self.count(|v| matches!(v, Verdict::Failed(_))) + self.problems.len()
    }

    pub fn skipped(&self) -> usize {
        self.count(|v| *v == Verdict::Skipped)
    }

    /// Returns whether no case failed and the selection held no problem.
    pub fn ok(&self) -> bool {
        self.failed() == 0
    }

    /// Returns what the parity of the cases counted, for a parity run.
    pub fn parity(&self) -> Option<&ParityCounts> {
        self.parity.as_ref()
    }
}

/// Run every case of `selection` under `options`, writing a line for each case that fails or is
/// updated to `out` as it ends, then a summary and each failure with its differences.
pub fn run(
    selection: Selection,
    options: &Options,
    out: &mut (dyn Write + Send),
) -> io::Result<Report> {
    let Selection { cases, problems } = selection;
    let out = Mutex::new(out);
    let next = AtomicUsize::new(0);
    let stop = AtomicBool::new(false);
    let ended: Mutex<Vec<Option<Verdict>>> = Mutex::new(vec![None; cases.len()]);
    let cover = options.covering.then(Arc::<Cover>::default);
    let counts: Mutex<ParityCounts> = Mutex::new(ParityCounts::default());
    let jobs = if options.fail_fast {
        1
    } else {
        options.jobs.max(1)
    };
    let written: io::Result<()> = thread::scope(|s| {
        let workers: Vec<_> = (0..jobs)
            .map(|_| {
                s.spawn(|| -> io::Result<()> {
                    loop {
                        if stop.load(Ordering::Relaxed) {
                            return Ok(());
                        }
                        let i = next.fetch_add(1, Ordering::Relaxed);
                        let Some(case) = cases.get(i) else {
                            return Ok(());
                        };
                        let (verdict, tally) =
                            covering(cover.as_ref(), i, || verdict(case, options));
                        if let Some((t, listing)) = tally {
                            counts.lock().expect("the counts lock").add(&t, &listing);
                        }
                        if options.fail_fast && matches!(verdict, Verdict::Failed(_)) {
                            stop.store(true, Ordering::Relaxed);
                        }
                        let line = diff::status(&case.name, &verdict, options.color);
                        if let Some(line) = line {
                            out.lock()
                                .expect("the output locks")
                                .write_all(line.as_bytes())?;
                        }
                        ended.lock().expect("the verdicts lock")[i] = Some(verdict);
                    }
                })
            })
            .collect();
        workers
            .into_iter()
            .try_for_each(|w| w.join().expect("a worker does not panic"))
    });
    written?;
    let ended = ended.into_inner().expect("the verdicts lock");
    let stopped = ended.iter().any(Option::is_none);
    let mut report = Report {
        cases: cases
            .iter()
            .zip(ended)
            .filter_map(|(c, v)| v.map(|v| (c.name.clone(), v)))
            .collect(),
        problems,
        stopped,
        parity: None,
    };
    let out = out.into_inner().expect("the output locks");
    if let Some(floor) = options.parity {
        let counts = counts.into_inner().expect("the counts lock");
        let (shown, problems) = parity::summary(&counts, floor == Floor::Asserted);
        out.write_all(shown.as_bytes())?;
        (report.problems).extend(problems.into_iter().map(|p| Found::at(None, p)));
        report.parity = Some(counts);
    }
    out.write_all(diff::summary(&report, options.color).as_bytes())?;
    Ok(report)
}

/// What a case's parity found, and the differences listed that it passes by.
type Paritied = Option<(Tally, Vec<parity::Listed>)>;

/// Run `case` and return its verdict, with its parity for a parity run. For an export, put its
/// trace in place when it passes, and leave none of an earlier run when it does not.
fn verdict(case: &Case, options: &Options) -> (Verdict, Paritied) {
    if !options.includes(case) {
        return (Verdict::Skipped, None);
    }
    let Some(dir) = &options.export else {
        return judged(case, options);
    };
    let at = shown(&case.root, &case.path);
    let failed = |e: String| Verdict::Failed(vec![Found::at(None, format!("{at}:0: export: {e}"))]);
    if let Err(e) = export::cleared(dir, &at) {
        return (failed(e), None);
    }
    let (verdict, tally) = judged(case, options);
    if tally.as_ref().is_some_and(|(t, _)| parity::covered(t))
        && let Err(e) = export::left(dir, &at)
    {
        return (failed(e), tally);
    }
    let traced =
        (tally.as_ref()).is_some_and(|(t, _)| matches!(t.export, Some(Export::Traced { .. })));
    if verdict == Verdict::Passed
        && traced
        && let Err(e) = export::placed(dir, &at)
    {
        return (failed(e), tally);
    }
    (verdict, tally)
}

/// Run `case` and return its verdict, writing the rows of its differences when `options` asks
/// for an update, with its parity for a parity run.
fn judged(case: &Case, options: &Options) -> (Verdict, Paritied) {
    let (mut found, tally) = differences(case, options);
    let tally = tally.map(|t| {
        let (differ, listing) = parity::found(case, &t);
        found.extend(differ.into_iter().map(|f| (f, false)));
        (t, listing)
    });
    if found.is_empty() {
        return (Verdict::Passed, tally);
    }
    if let Some(update) = options.update
        && let Some(edits) = writes(&found, update)
    {
        let v = match update::write(case, &edits) {
            Ok(()) => Verdict::Updated,
            Err(e) => Verdict::Failed(vec![Found::at(None, e)]),
        };
        return (v, tally);
    }
    let v = Verdict::Failed(found.into_iter().map(|(f, _)| f).collect());
    (v, tally)
}

/// What an update writes in a directive, by the line it starts on.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Edit {
    Rows(usize, Vec<String>),
    Refusal {
        line: usize,
        want: String,
        got: String,
    },
}

/// Returns what `update` writes for difference `f`, if anything.
fn edit(f: &Found, update: Update) -> Option<Edit> {
    let line = f.line?;
    if let Some(Compared { actual: got, .. }) = &f.rows {
        return Some(Edit::Rows(line, got.clone()));
    }
    match (update, f.rewrite.as_ref()?) {
        (Update::Rows, _) => None,
        (Update::All, Rewrite::Rows(rows)) => Some(Edit::Rows(line, rows.clone())),
        (Update::All, Rewrite::Refusal { want, got }) => Some(Edit::Refusal {
            line,
            want: want.clone(),
            got: got.clone(),
        }),
    }
}

/// Returns what `update` writes for `found`, each difference marked with whether it is written.
/// Returns `None` when one difference has nothing to write, or is not written and got other than
/// what is written.
fn writes(found: &[(Found, bool)], update: Update) -> Option<Vec<Edit>> {
    let written: Vec<Edit> = found
        .iter()
        .filter(|(_, w)| *w)
        .filter_map(|(f, _)| edit(f, update))
        .collect();
    let covered = |f: &Found| edit(f, update).is_some_and(|e| written.contains(&e));
    found
        .iter()
        .filter(|(f, w)| *w || !covered(f))
        .map(|(f, w)| edit(f, update).filter(|_| *w))
        .collect()
}

/// Returns each difference of `case`, with whether an update writes its rows.
fn differences(case: &Case, options: &Options) -> (Vec<(Found, bool)>, Option<Tally>) {
    let parity = options.parity.is_some();
    let export = options.export.as_deref().map(export::aside);
    let engine = || match &options.isolate {
        Some(program) => child::on_engine(program, case, parity, export.as_deref()),
        None => checked(case, parity, export.as_deref()),
    };
    match case.format {
        Format::Scripts => {
            let (found, tally) = engine();
            (found.into_iter().map(|f| (f, true)).collect(), tally)
        }
        Format::Conformance => {
            let mut out = Vec::new();
            if options.sides.reference() {
                out.extend(on_reference(case).into_iter().map(|f| (f, true)));
            }
            if !options.sides.engine() {
                return (out, None);
            }
            let (found, tally) = engine();
            out.extend(found.into_iter().map(|f| (f, false)));
            (out, tally)
        }
    }
}

/// Returns each difference of the conformance file `case` on the reference.
pub fn on_reference(case: &Case) -> Vec<Found> {
    conformance(case, "reference", crate::on_reference)
}

/// Returns each difference of `case` on the engine over the simulator, in this process.
pub fn on_engine(case: &Case) -> Vec<Found> {
    checked(case, false, None).0
}

/// Returns each difference of `case` on the engine over the simulator, in this process, and
/// when `parity`, what comparing that run with a run through the client finds, writing its trace
/// under `export` when one.
#[cfg_attr(
    not(feature = "scripts"),
    expect(
        unused_variables,
        reason = "remove when a runner without the `scripts` feature exports a trace"
    )
)]
pub fn checked(case: &Case, parity: bool, export: Option<&Path>) -> (Vec<Found>, Option<Tally>) {
    match case.format {
        #[cfg(feature = "scripts")]
        Format::Conformance if parity => {
            let mut tally = None;
            let found = conformance(case, "engine", |script, dir| {
                let at = shown(&case.root, &case.path);
                let (found, t) = crate::parity::checked(script, dir, export.map(|e| (e, &*at)));
                tally = Some(t);
                found
            });
            (found, tally)
        }
        #[cfg(not(feature = "scripts"))]
        Format::Conformance if parity => unbuilt(case),
        Format::Conformance => (conformance(case, "engine", crate::on_engine), None),
        #[cfg(feature = "scripts")]
        Format::Scripts => crate::scripted::checked_file(&case.root, &case.path, parity, export),
        #[cfg(not(feature = "scripts"))]
        Format::Scripts => unbuilt(case),
    }
}

/// Returns the difference of `case` that a runner built without the `scripts` feature cannot run.
#[cfg(not(feature = "scripts"))]
fn unbuilt(case: &Case) -> (Vec<Found>, Option<Tally>) {
    let at = shown(&case.root, &case.path);
    let message = format!("{at}: the runner is built without the `scripts` feature");
    (vec![Found::at(None, message)], None)
}

/// Returns each difference `run` finds in the conformance file `case`, its head naming `side`.
fn conformance(
    case: &Case,
    side: &str,
    run: impl FnOnce(&Script, &Path) -> Vec<Difference>,
) -> Vec<Found> {
    let at = shown(&case.root, &case.path);
    let text = match fs::read_to_string(&case.path) {
        Ok(t) => t,
        Err(e) => return vec![Found::at(None, format!("{at}: {e}"))],
    };
    let script = match parse(&text) {
        Ok(s) => s,
        Err(d) => return vec![Found::at(None, format!("{at}:{}: {}", d.line, d.message))],
    };
    let dir = case.path.parent().unwrap_or(Path::new(""));
    run(&script, dir)
        .into_iter()
        .map(|d| {
            let directive = script.directives().iter().find(|x| x.line() == d.line);
            let expected = directive.and_then(|x| match x.kind() {
                Kind::Query { rows, rowsort, .. } => Some((rows.clone(), *rowsort)),
                _ => None,
            });
            let rewrite = match (directive.map(Directive::kind), &d.got) {
                (
                    Some(Kind::Error { reason, fields }),
                    Some(Got::Refused { reason: r, detail }),
                ) => restated(reason, fields, r, detail),
                _ => None,
            };
            let rows = match (expected, d.got) {
                (Some((mut expected, rowsort)), Some(Got::Rows(mut got))) => {
                    if rowsort {
                        expected.sort();
                        got.sort();
                    }
                    Some(Compared {
                        expected,
                        actual: got,
                    })
                }
                _ => None,
            };
            Found {
                line: (d.line > 0).then_some(d.line),
                head: format!("{at}:{}: {side}: {}", d.line, d.message),
                values: None,
                rows,
                rewrite,
            }
        })
        .collect()
}

/// Returns the rewrite of an `error` directive stating `reason` with `fields` that got refusal
/// `detail` of constructor `got`: the constructor and the value of each field it lists, or `None`
/// when `detail` lacks one.
fn restated(reason: &str, fields: &[ReasonField], got: &str, detail: &str) -> Option<Rewrite> {
    let (_, values) = adtb_testkit::script::reason(detail)?;
    let listed = fields
        .iter()
        .map(|field| {
            let got = values.iter().find(|v| v.name == field.name)?;
            Some(got.clone())
        })
        .collect::<Option<Vec<_>>>()?;
    Some(Rewrite::Refusal {
        want: adtb_testkit::script::reason_text(reason, fields),
        got: adtb_testkit::script::reason_text(got, &listed),
    })
}

/// Run every case of `corpus` at `under` without colour or update. Returns how many passed, or
/// what the run printed when one failed or the selection held no case.
pub fn passes(corpus: &Corpus, under: &Path, options: &Options) -> Result<usize, String> {
    passes_selected(select(corpus, under), options)
}

/// Run every case of `selection` as [`passes`] does.
pub fn passes_selected(selection: Selection, options: &Options) -> Result<usize, String> {
    let options = Options {
        update: None,
        color: false,
        ..options.clone()
    };
    let mut out = Vec::new();
    let report = run(selection, &options, &mut out).expect("a vector takes bytes");
    if report.ok() {
        Ok(report.passed())
    } else {
        Err(String::from_utf8_lossy(&out).into_owned())
    }
}
