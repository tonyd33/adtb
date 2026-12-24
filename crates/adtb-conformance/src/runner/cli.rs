//! The command line of the `adtb-conformance` binary.

use std::io::{self, IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::thread;

use clap::{Parser, Subcommand};

use super::{CONFORMANCE, Corpus, Floor, Format, Options, SCRIPTS, Selection, Sides, Update};
use crate::probe;
use crate::{Found, runner};

#[derive(Debug, Parser)]
#[command(
    name = "adtb-conformance",
    about = "Run the conformance files under `conformance/` on the reference interpreter and on \
             the engine, and the engine scripts under `crates/adtb-sim/scripts/` on the engine \
             over the simulator, from the workspace root. Print each case that fails or is \
             updated, a summary, and each difference with its rows as a diff.",
    after_help = "Exits 0 when every case passes or is updated, 1 when one fails, 2 on a usage \
                  error.",
    args_conflicts_with_subcommands = true
)]
struct Cli {
    #[command(flatten)]
    run: Run,
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Debug, clap::Args)]
struct Run {
    #[arg(
        long,
        value_name = "PATH",
        help = "run only this case file, or every case under this directory, of either corpus"
    )]
    file_name: Vec<PathBuf>,
    #[arg(
        short,
        long,
        value_name = "PATTERN",
        help = "run only the cases whose name, their path under the corpus without `.test`, \
                holds PATTERN"
    )]
    include: Option<String>,
    #[arg(
        short,
        long,
        value_name = "N",
        help = "run N cases, or replay N traces, at a time (default: the logical CPUs)"
    )]
    jobs: Option<usize>,
    #[arg(
        long,
        help = "stop at the first case that fails, running one case at a time"
    )]
    fail_fast: bool,
    #[arg(
        short,
        long,
        value_name = "WHAT",
        num_args = 0..=1,
        require_equals = true,
        default_missing_value = "rows",
        help = "write what each differing directive got in place of what it expects, the \
                reference's outcome for a conformance file, never the engine's: its rows, or with \
                `all` also its refusal and the members of a plan where it differs, all or \
                nothing per case"
    )]
    update: Option<UpdateArg>,
    #[arg(
        long,
        conflicts_with = "engine",
        help = "run the conformance files on the reference only, and no engine script"
    )]
    reference: bool,
    #[arg(long, help = "run the conformance files on the engine only")]
    engine: bool,
    #[arg(
        long,
        conflicts_with_all = ["reference", "update"],
        help = "run each conformance file and engine script in process and through the Rust \
                client to a server over the simulated network, failing on any difference in \
                rows, refusal, completion position or attempts; print the operations compared, \
                the steps with no wire form by kind and the messages sent, and with every case \
                selected fail when a message of the parity table no case sends"
    )]
    parity: bool,
    #[arg(
        long,
        value_name = "DIR",
        requires = "parity",
        help = "write the trace of each case that passes under DIR: the operations of its run \
                through the client, the outcome each had in process, the database file they start \
                from and the descriptor of each bundle they bind; and, for the end-to-end tests of \
                a client, an authority, server and client certificate under DIR/tls"
    )]
    export: Option<PathBuf>,
    #[arg(
        long,
        value_name = "DIR",
        requires = "parity",
        conflicts_with_all = ["export", "compare"],
        help = "replay the trace under DIR of each case selected that exports one through the Rust \
                client against an `adtb serve` it starts over a copy of the trace's setup, writing \
                `observed-rust.json` beside it, and fail on a trace not there"
    )]
    replay: Option<PathBuf>,
    #[arg(
        long,
        value_name = "FILE",
        requires = "replay",
        help = "the `adtb` binary to serve with, built with the `testing` feature of `adtb-shell`; by \
                default the one beside this program"
    )]
    adtb: Option<PathBuf>,
    #[arg(
        long,
        value_name = "FILE",
        requires = "replay",
        help = "replay each trace as an export under way puts it in place, until FILE exists; by \
                default every trace is in place when the replay starts"
    )]
    until: Option<PathBuf>,
    #[arg(
        long,
        value_name = "DIR",
        requires_all = ["parity", "observed"],
        conflicts_with = "export",
        help = "compare `observed-LANG.json` of each trace under DIR with the trace, failing on a \
                difference not listed, a trace with no observed file, a message of the parity table \
                no observed file sent, and when the traces are not those of the cases selected"
    )]
    compare: Option<PathBuf>,
    #[arg(
        long,
        value_name = "LANG",
        requires = "compare",
        help = "the observed files' language"
    )]
    observed: Option<String>,
    #[arg(
        long,
        value_name = "N",
        default_value_t = 0,
        requires = "observed",
        help = "how many traces with a call have no observed file, as LANG has no generator to make \
                the call with: with every case selected exactly N, and never more"
    )]
    waiting: usize,
    #[arg(long, help = "print no colour")]
    no_color: bool,
}

/// What `--update` writes.
#[derive(Clone, Copy, Debug, clap::ValueEnum)]
enum UpdateArg {
    Rows,
    All,
}

#[derive(Debug, Subcommand)]
enum Command {
    #[command(
        about = "Check the schema FILE and the ad hoc TEXT, printing each refusal with its line \
                 and column. Then run TEXT on a fresh database of the reference interpreter and \
                 of the engine over the simulator, print each outcome and whether they agree. \
                 TEXT `-` reads the text from stdin.",
        after_help = "Exits 0 when the sides agree, 1 when they differ or a side fails to load, \
                      2 when the schema or the text is refused or NAME names nothing.",
        args_override_self = true
    )]
    Probe(probe::Args),
    /// Run one conformance file, or with `--script` one engine script, on the engine and print
    /// its differences as one JSON line.
    #[command(hide = true)]
    EngineCase {
        #[arg(long)]
        script: bool,
        #[arg(long)]
        parity: bool,
        #[arg(long)]
        export: Option<PathBuf>,
        root: PathBuf,
        file: PathBuf,
    },
    /// Write under DIR the certificates an export writes there for the end-to-end tests of a
    /// client.
    #[command(hide = true)]
    Certs { dir: PathBuf },
}

/// Run the command `std::env::args` names.
#[expect(
    clippy::print_stdout,
    clippy::print_stderr,
    reason = "goes if main stops printing the report, the probe's output and usage errors"
)]
pub fn main() -> ExitCode {
    let cli = Cli::parse();
    match cli.command {
        Some(Command::Probe(args)) => {
            let ran = args.resolve().and_then(|a| probe::probe(&a));
            match ran {
                Ok((out, code)) => {
                    print!("{out}");
                    code
                }
                Err(e) => {
                    eprintln!("adtb-conformance probe: {e}");
                    ExitCode::from(2)
                }
            }
        }
        Some(Command::EngineCase {
            script,
            parity,
            export,
            root,
            file,
        }) => {
            let format = if script {
                Format::Scripts
            } else {
                Format::Conformance
            };
            let corpus = Corpus { format, root };
            let selection = runner::select(&corpus, &file);
            match (selection.cases.as_slice(), selection.problems.as_slice()) {
                ([case], []) => {
                    let (found, tally) = runner::checked(case, parity, export.as_deref());
                    println!("{}", runner::encode(&found, tally.as_ref()));
                    ExitCode::SUCCESS
                }
                (cases, problems) => {
                    let problems: Vec<String> = problems.iter().map(Found::shown).collect();
                    eprintln!(
                        "adtb-conformance engine-case: {} selects {} cases, not one: {}",
                        file.display(),
                        cases.len(),
                        problems.join("; ")
                    );
                    ExitCode::from(2)
                }
            }
        }
        Some(Command::Certs { dir }) => exit(certs(&dir).map(|()| ExitCode::SUCCESS)),
        None => exit(corpora(&cli.run)),
    }
}

/// Returns the exit code of `ran`, printing why it failed.
#[expect(
    clippy::print_stderr,
    reason = "goes if main stops printing usage errors"
)]
fn exit(ran: Result<ExitCode, String>) -> ExitCode {
    ran.unwrap_or_else(|e| {
        eprintln!("adtb-conformance: {e}");
        ExitCode::from(2)
    })
}

#[cfg(feature = "scripts")]
fn certs(dir: &Path) -> Result<(), String> {
    crate::trace::certs::written(dir)
}

#[cfg(not(feature = "scripts"))]
fn certs(_: &Path) -> Result<(), String> {
    Err(UNBUILT.to_owned())
}

/// Why a runner built without the `scripts` feature makes no trace and reads none.
#[cfg(not(feature = "scripts"))]
const UNBUILT: &str = "the runner is built without the `scripts` feature";

/// The corpora under the working directory, their roots made absolute.
fn roots() -> Result<[Corpus; 2], String> {
    let root = |format, dir: &str| {
        Path::new(dir)
            .canonicalize()
            .map(|root| Corpus { format, root })
            .map_err(|e| format!("{dir}: {e}; run from the workspace root"))
    };
    Ok([
        root(Format::Conformance, CONFORMANCE)?,
        root(Format::Scripts, SCRIPTS)?,
    ])
}

/// Returns the selection of each path `run` names, or of each corpus when it names none.
fn selections(run: &Run, sides: Sides) -> Result<Vec<Selection>, String> {
    let corpora = roots()?;
    let wanted = |c: &Corpus| {
        c.format == Format::Conformance || (sides != Sides::Reference && cfg!(feature = "scripts"))
    };
    let mut out = Vec::new();
    if run.file_name.is_empty() {
        out.extend(
            corpora
                .iter()
                .filter(|c| wanted(c))
                .map(|c| runner::select(c, &c.root)),
        );
    }
    for path in &run.file_name {
        let full = path
            .canonicalize()
            .map_err(|e| format!("{}: {e}", path.display()))?;
        let corpus = corpora
            .iter()
            .find(|c| full.starts_with(&c.root))
            .ok_or_else(|| {
                format!(
                    "{}: under neither `{CONFORMANCE}` nor `{SCRIPTS}` of the working directory",
                    path.display()
                )
            })?;
        if corpus.format == Format::Scripts && !cfg!(feature = "scripts") {
            return Err(format!(
                "{}: the runner is built without the `scripts` feature; run `cargo conformance`",
                path.display()
            ));
        }
        if wanted(corpus) {
            out.push(runner::select(corpus, &full));
        }
    }
    let conformance = out
        .iter()
        .any(|s| s.cases.iter().any(|c| c.format == Format::Conformance));
    if run.update.is_some() && sides == Sides::Engine && conformance {
        return Err(
            "`--update` takes the reference's outcome; the engine never writes what a \
             conformance file expects"
                .into(),
        );
    }
    Ok(out)
}

/// Returns the name of each case `run` selects whose export writes a trace.
#[cfg(feature = "scripts")]
fn exporting(run: &Run) -> Result<std::collections::BTreeSet<String>, String> {
    let selections = selections(run, Sides::Both)?;
    let problems: Vec<String> = (selections.iter())
        .flat_map(|s| &s.problems)
        .map(Found::shown)
        .collect();
    if !problems.is_empty() {
        return Err(problems.join("; "));
    }
    let options = Options {
        include: run.include.clone(),
        ..Options::new(Sides::Both, 1)
    };
    let cases = selections.iter().flat_map(|s| &s.cases);
    runner::traced(cases.filter(|c| options.includes(c))).map_err(str::to_owned)
}

/// Replay or compare the traces `run` names. Returns `None` when it names none.
#[cfg(feature = "scripts")]
fn traced(run: &Run) -> Option<Result<ExitCode, String>> {
    let ran = match (&run.replay, &run.compare, &run.observed) {
        (Some(dir), None, _) => {
            let adtb = match &run.adtb {
                Some(a) => Ok(a.clone()),
                None => std::env::current_exe()
                    .map(|p| p.with_file_name("adtb"))
                    .map_err(|e| format!("this program's path: {e}")),
            };
            let jobs = (run.jobs)
                .unwrap_or_else(|| thread::available_parallelism().map_or(1, usize::from));
            adtb.and_then(|a| Ok((a, exporting(run)?)))
                .and_then(|(a, cases)| {
                    let taken = (cases, run.until.as_deref());
                    crate::trace::replay::replay(dir, taken, &a, jobs)
                })
        }
        (None, Some(dir), Some(lang)) => exporting(run).and_then(|cases| {
            let whole = run.file_name.is_empty() && run.include.is_none();
            crate::trace::compare::compare(dir, (&cases, whole), (lang, run.waiting))
        }),
        _ => return None,
    };
    Some(ran.and_then(|(shown, problems)| {
        let mut out = io::stdout();
        let mut text = shown;
        text.extend(problems.iter().map(|p| format!("{p}\n")));
        out.write_all(text.as_bytes())
            .and_then(|()| out.flush())
            .map_err(|e| format!("stdout: {e}"))?;
        Ok(if problems.is_empty() {
            ExitCode::SUCCESS
        } else {
            ExitCode::FAILURE
        })
    }))
}

#[cfg(not(feature = "scripts"))]
fn traced(run: &Run) -> Option<Result<ExitCode, String>> {
    (run.replay.is_some() || run.compare.is_some()).then(|| Err(UNBUILT.to_owned()))
}

fn corpora(run: &Run) -> Result<ExitCode, String> {
    if let Some(ran) = traced(run) {
        return ran;
    }
    let sides = match (run.reference, run.engine) {
        (true, _) => Sides::Reference,
        (_, true) => Sides::Engine,
        _ => Sides::Both,
    };
    let selections = selections(run, sides)?;
    let program = std::env::current_exe().map_err(|e| format!("this program's path: {e}"))?;
    let options = Options {
        sides,
        update: run.update.map(|u| match u {
            UpdateArg::Rows => Update::Rows,
            UpdateArg::All => Update::All,
        }),
        include: run.include.clone(),
        jobs: run
            .jobs
            .unwrap_or_else(|| thread::available_parallelism().map_or(1, usize::from)),
        fail_fast: run.fail_fast,
        color: !run.no_color
            && io::stdout().is_terminal()
            && std::env::var_os("NO_COLOR").is_none(),
        isolate: Some(program),
        export: run.export.clone(),
        parity: run
            .parity
            .then_some(if run.file_name.is_empty() && run.include.is_none() {
                Floor::Asserted
            } else {
                Floor::Unasserted
            }),
    };
    let mut all = Selection::default();
    for s in selections {
        all.cases.extend(s.cases);
        all.problems.extend(s.problems);
    }
    if let Some(include) = &run.include
        && !all.cases.iter().any(|c| options.includes(c))
    {
        return Err(format!("`--include {include}` selects no case"));
    }
    let mut out = io::stdout();
    let report = runner::run(all, &options, &mut out).map_err(|e| format!("stdout: {e}"))?;
    out.flush().map_err(|e| format!("stdout: {e}"))?;
    if let Some(dir) = &run.export {
        certs(dir)?;
    }
    Ok(if report.ok() {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    })
}

/// Returns the probe's arguments when `args`, after the program name, name the probe.
#[cfg(test)]
pub(crate) fn probe_args(args: &[&str]) -> Result<probe::Args, clap::Error> {
    let all = ["adtb-conformance", "probe"]
        .into_iter()
        .chain(args.iter().copied());
    match Cli::try_parse_from(all)?.command {
        Some(Command::Probe(a)) => Ok(a),
        other => panic!("the probe parses as another command: {other:?}"),
    }
}

#[cfg(test)]
mod tests {
    use clap::CommandFactory;

    use super::*;

    #[test]
    fn the_command_is_well_formed() {
        Cli::command().debug_assert();
    }
}
