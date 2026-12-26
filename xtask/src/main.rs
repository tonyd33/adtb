//! `cargo xtask test [NEXTEST ARGS]`, `cargo xtask lint`, `cargo xtask size`, `cargo xtask layers`
//! and `cargo xtask check [REVSET]`: the workspace's test run under a memory limit, its TQL rules,
//! its source-size limits, its module layering and its full set of checks.

#[cfg(test)]
extern crate adtb_heap_cap as _;

mod cfg;
mod check;
mod counter;
mod grammar;
mod layers;
mod lint;
mod listing;
mod nodes;
mod ratchet;
mod repo;
mod scope;
mod sdk;
mod sets;
mod signals;
mod size;
mod step;
mod test;
mod tree;
mod workspace;

use std::ffi::OsString;
use std::io::Write;
use std::path::PathBuf;
use std::process::ExitCode;

use clap::{Parser, Subcommand};

use crate::sdk::Replay;
use crate::workspace::Workspace;

#[derive(Debug, Parser)]
#[command(
    name = "cargo xtask",
    bin_name = "cargo xtask",
    about = "Test and check the adtb workspace."
)]
struct Args {
    #[command(subcommand)]
    task: Task,
}

#[derive(Debug, Subcommand)]
enum Task {
    /// Run `cargo nextest run --no-fail-fast ARGS` over the workspace in a memory-limited scope.
    ///
    /// First build the test binaries ARGS select with `cargo nextest run --no-run ARGS` and write
    /// their listing, which the test of every test binary's heap cap reads in place of building. The full output goes to
    /// `target/test.txt`, the build's when it fails. Prints the build errors, the summary with every
    /// failed, killed and timed out test and each failed test's output, the scope's peak memory
    /// and that path, and fails when nextest does, having removed the check's record of each test
    /// binary built.
    ///
    /// The scope is a systemd user scope of its own under `adtb.slice`, holding at most 14G.
    /// `adtb.slice`, every run together, is throttled past 60% of the machine's memory and holds
    /// at most 75%. Neither swaps. Past a limit the kernel kills a process under it, nextest
    /// reports it as SIGKILL and the run goes on. With no systemd user manager the run is
    /// unlimited, and says so.
    Test {
        /// Arguments to `cargo nextest run`.
        #[arg(
            value_name = "NEXTEST ARGS",
            trailing_var_arg = true,
            allow_hyphen_values = true
        )]
        args: Vec<OsString>,
    },
    /// Run every check of the workspace in one memory-limited scope, as `test` does.
    ///
    /// Skip each node of the node table that passed here on the same inputs, and print why each other
    /// one runs. Fail at once when another check runs in the target directory.
    /// Clippy lints the workspace with every target, then each member but two that need test features
    /// without test targets or any feature of a member.
    /// Build the test binaries and the programs they start in one build stage; the tests and the damage profile run them and
    /// build nothing. In a scope of its own on at least 8 cores, run the build beside clippy,
    /// building into `clippy` under the target directory, and once the build passes run the tests
    /// and the damage profile at once, the damage profile on a quarter of the cores' test threads
    /// and the tests on a thread for every core; when clippy fails, kill whichever of the build,
    /// the tests and the damage profile run and report them stopped, and the others as did not
    /// run. Otherwise run clippy, then, once it passes, the build, then, once it passes, the
    /// tests, then the damage profile. Beside them run rustfmt,
    /// the TQL rules, cargo-deny, cargo-shear, the source-size limits, the rules of the nested
    /// `AGENTS.md` files and `docs/SUMMARY.md` and the files named `*_tests.rs` among the files
    /// git tracks, the documentation build
    /// and its link check, the editor grammar's generated sources and its corpus and highlight
    /// tests, the module layering, the Loom models and Miri.
    /// Each stage's output goes to `check/STAGE.log` under the target directory. Print each
    /// stage's wall time, CPU time and user instructions as it ends, with the whole output of one that failed, and fail when any
    /// stage fails. Miri needs `ADTB_NIGHTLY_BIN`, which the dev shell sets.
    Check {
        /// Also check the lint allowlist, the size budget and the upward references against those
        /// of the parent of the revset's root.
        #[arg(value_name = "REVSET")]
        revset: Option<String>,
        /// Run every node whatever passed before, and replay the corpus through the Rust client
        /// beside the TypeScript and the Python one, as CI does. Where the kernel refuses to watch
        /// what a node opens, run the nodes unwatched and record none.
        #[arg(long)]
        all: bool,
    },
    /// Run one stage of `check` in this process.
    #[command(hide = true)]
    Stage {
        #[arg(value_parser = check::Stage::parse)]
        stage: check::Stage,
        /// The root of the workspace and its target directory, by default those cargo reports.
        #[arg(long, num_args = 2, value_names = ["ROOT", "TARGET"])]
        at: Option<Vec<PathBuf>>,
        /// Check the lint allowlist, the size budget or the upward references against those at
        /// this revision.
        #[arg(long, value_name = "REV")]
        base: Option<String>,
        /// Run the tests or the damage search on this many test threads.
        #[arg(long, value_name = "N")]
        test_threads: Option<usize>,
        /// Build clippy into `clippy` under the target directory.
        #[arg(long)]
        own_target: bool,
        /// Leave the test binary of this nextest id out of the tests.
        #[arg(long, value_name = "ID")]
        skip: Vec<String>,
        /// Write the traces or replay them: `all`, `sdks` or `none: WHY`.
        #[arg(long, value_parser = Replay::parse, default_value = "none: this stage runs alone")]
        replay: Replay,
    },
    /// Run a command and fail when it opens a file its node does not declare.
    #[command(hide = true)]
    Watch {
        /// The node, by default the test binary nextest names.
        #[arg(long)]
        node: Option<String>,
        #[arg(last = true, required = true)]
        command: Vec<OsString>,
    },
    /// Run the TQL rules `lint/rules.toml` declares, with `tql` from PATH.
    ///
    /// Print `FILE:LINE: ROW` for each site of a zero row, and each file whose count of a
    /// ratchet row differs from its entry in `lint/allowlist.toml`, a missing entry counting as
    /// 0, each failing row's lines followed once by its `why` and `fix`. Fails when it prints, and
    /// when a row of `lint/rules.toml` lacks a `why` or a `fix`.
    Lint {
        /// Also fail when an entry of the allowlist is above the one of the allowlist at REV.
        #[arg(long, value_name = "REV")]
        against: Option<String>,
        /// Print the allowlist for the tree instead of checking it.
        #[arg(long, conflicts_with = "against")]
        counts: bool,
    },
    /// Count the tokens of each Rust source git tracks or would track, and of each one a member's
    /// module tree reaches, with `rust-code-analysis-cli` from PATH, as its Halstead length.
    ///
    /// Print each member holding more production or test tokens than its budget in
    /// `lint/size.toml`, a missing entry counting as 0, each source past 10000 tokens beyond its
    /// entry, each source whose bytes under nodes the tool cannot parse differ from its entry, and
    /// each `#[path]` or `include!` naming a file outside its member or no `.rs` file. Fails when it
    /// prints.
    Size {
        /// Also fail when an entry of the budget is above the one of the budget at REV.
        #[arg(long, value_name = "REV")]
        against: Option<String>,
        /// Print the budget for the tree instead of checking it.
        #[arg(long, conflicts_with = "against")]
        counts: bool,
    },
    /// Read the module tree of each crate of a package not marked `test-support = true`, its code
    /// compiled for tests left out, and resolve each path its code writes to the module defining
    /// what it names.
    ///
    /// Print each crate with more than two top-level modules whose modules differ from its order
    /// in `lint/layers.toml`, each pair of layers whose references from the lower to the higher
    /// differ from its entry there, a missing entry counting as 0, each macro it cannot place and
    /// each `include!` the size stage does not list, each such package whose build without the
    /// feature `testing` reaches a test-support crate or a feature `testing`, or with it a
    /// test-support crate but the ones it may, and each workspace crate one of those may not be
    /// built with, read from `cargo metadata --offline`. Fails when it prints.
    Layers {
        /// Also fail when an entry of the counts is above the one of the counts at REV.
        #[arg(long, value_name = "REV")]
        against: Option<String>,
        /// Print the file for the tree instead of checking it.
        #[arg(long, conflicts_with = "against")]
        counts: bool,
    },
}

fn main() -> ExitCode {
    let args = match Args::try_parse() {
        Ok(args) => args,
        Err(e) => return usage(&e),
    };
    let result = zero_core_limit().and_then(|()| match args.task {
        Task::Test { args } => {
            scope::enter("test").and_then(|()| test::run(&Workspace::find()?, &args))
        }
        Task::Check { revset, all } => scope::enter("check")
            .and_then(|()| check::run(&Workspace::find()?, revset.as_deref(), all)),
        Task::Stage {
            stage,
            at,
            base,
            test_threads,
            own_target,
            skip,
            replay,
        } => check::stage(
            &match at.as_deref() {
                Some([root, target]) => Workspace {
                    root: root.clone(),
                    target: target.clone(),
                },
                _ => Workspace::find()?,
            },
            stage,
            base.as_deref(),
            test_threads,
            own_target,
            &skip,
            &replay,
        ),
        Task::Watch { node, command } => nodes::watch(node, &command),
        Task::Lint { against, counts } => {
            lint::run(&Workspace::find()?, against.as_deref(), counts)
        }
        Task::Size { against, counts } => {
            size::run(&Workspace::find()?, against.as_deref(), counts)
        }
        Task::Layers { against, counts } => {
            layers::run(&Workspace::find()?, against.as_deref(), counts)
        }
    });
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => match writeln!(std::io::stderr(), "xtask: {e}") {
            Ok(()) => ExitCode::FAILURE,
            Err(_) => ExitCode::from(2),
        },
    }
}

/// Print `e`. Returns 2 for a usage error and 0 for help.
fn usage(e: &clap::Error) -> ExitCode {
    if e.print().is_err() || e.use_stderr() {
        ExitCode::from(2)
    } else {
        ExitCode::SUCCESS
    }
}

/// Set this process's soft `RLIMIT_CORE` to zero and keep its hard limit, for every command it
/// starts.
fn zero_core_limit() -> Result<(), String> {
    let mut limit = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: the pointer names an `rlimit` the call fills.
    if unsafe { libc::getrlimit(libc::RLIMIT_CORE, &raw mut limit) } != 0 {
        return Err(format!(
            "core limit: getrlimit failed: {}",
            std::io::Error::last_os_error()
        ));
    }
    limit.rlim_cur = 0;
    // SAFETY: the pointer names an initialised `rlimit`.
    if unsafe { libc::setrlimit(libc::RLIMIT_CORE, &raw const limit) } != 0 {
        return Err(format!(
            "core limit: setrlimit failed: {}",
            std::io::Error::last_os_error()
        ));
    }
    Ok(())
}
