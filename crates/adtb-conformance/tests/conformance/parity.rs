//! The parity run: each conformance file and engine script whose steps have a wire form, made in
//! process and through the Rust client to a server over the simulated network, every operation's
//! outcome compared. Each case runs in a process of the `adtb-conformance` binary.

use std::path::{Path, PathBuf};
use std::thread;

use adtb_conformance::runner::{self, Corpus, Floor, Format, Options, Selection, Sides};

/// How many cases run at once.
const MOST_WORKERS: usize = 8;

/// How many tests the engine scripts are spread over.
const SCRIPT_PARTS: usize = 8;

fn workspace() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn corpus(format: Format) -> Corpus {
    let dir = match format {
        Format::Conformance => runner::CONFORMANCE,
        Format::Scripts => runner::SCRIPTS,
    };
    Corpus::new(format, workspace().join(dir))
}

fn options(floor: Floor) -> Options {
    let jobs = thread::available_parallelism().map_or(4, |n| n.get().min(MOST_WORKERS));
    let program = PathBuf::from(env!("CARGO_BIN_EXE_adtb-conformance"));
    Options::new(Sides::Engine, jobs)
        .isolated(program)
        .parity(floor)
}

/// Run the parity of every case of `selection` and fail naming each difference.
fn agrees(selection: Selection, floor: Floor) {
    let cases = selection.cases().len();
    assert!(cases > 0, "the selection holds cases");
    let hung = (selection.cases().iter())
        .filter(|c| runner::parity_hangs(c))
        .count();
    let passed =
        runner::passes_selected(selection, &options(floor)).unwrap_or_else(|out| panic!("{out}"));
    assert_eq!(cases - hung, passed);
}

fn scripts(part: usize) {
    let c = corpus(Format::Scripts);
    let root = workspace().join(runner::SCRIPTS);
    agrees(
        runner::select(&c, &root).part(part, SCRIPT_PARTS),
        Floor::Unasserted,
    );
}

#[test]
fn conformance_files() {
    let c = corpus(Format::Conformance);
    let root = workspace().join(runner::CONFORMANCE);
    agrees(runner::select(&c, &root), Floor::Unasserted);
}

/// The cases that send each message of the parity table between them.
const FLOOR: [&str; 3] = [
    "bundles/only-an-admitted-call-fixes-a-transactions-version.test",
    "api/temp-relations-across-transaction-calls.test",
    "api/key-violation-names-key.test",
];

#[test]
fn the_floor_cases_send_every_message_of_the_parity_table() {
    let c = corpus(Format::Scripts);
    let root = workspace().join(runner::SCRIPTS);
    let mut all = Selection::default();
    for case in FLOOR {
        all.extend(runner::select(&c, &root.join(case)));
    }
    agrees(all, Floor::Asserted);
}

#[test]
fn scripts_0() {
    scripts(0);
}

#[test]
fn scripts_1() {
    scripts(1);
}

#[test]
fn scripts_2() {
    scripts(2);
}

#[test]
fn scripts_3() {
    scripts(3);
}

#[test]
fn scripts_4() {
    scripts(4);
}

#[test]
fn scripts_5() {
    scripts(5);
}

#[test]
fn scripts_6() {
    scripts(6);
}

#[test]
fn scripts_7() {
    scripts(7);
}
