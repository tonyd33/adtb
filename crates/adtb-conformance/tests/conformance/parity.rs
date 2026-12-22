//! The parity floor: the cases that send each message of the parity table between them, and the
//! cases `parity-differs.txt` lists. The area tests of the conformance suite and the engine
//! scripts run every case's parity.

use std::path::{Path, PathBuf};
use std::thread;

use adtb_conformance::runner::{self, Corpus, Floor, Format, Options, Selection, Sides};

/// How many cases run at once.
const MOST_WORKERS: usize = 8;

fn workspace() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

/// The cases that send each message of the parity table between them, none listed as differing.
const FLOOR: [&str; 4] = [
    "bundles/interactive-refusals-leave-renewal-and-transaction.test",
    "registration/binding/call-renews-when-served.test",
    "api/cancelled-call-leaves-transaction-open.test",
    "api/key-violation-names-key.test",
];

#[test]
fn the_floor_cases_send_every_message_of_the_parity_table() {
    let c = Corpus::new(Format::Scripts, workspace().join(runner::SCRIPTS));
    let root = workspace().join(runner::SCRIPTS);
    let mut all = Selection::default();
    for case in FLOOR {
        all.extend(runner::select(&c, &root.join(case)));
    }
    let cases = all.cases().len();
    assert_eq!(FLOOR.len(), cases);
    let jobs = thread::available_parallelism().map_or(4, |n| n.get().min(MOST_WORKERS));
    let program = PathBuf::from(env!("CARGO_BIN_EXE_adtb-conformance"));
    let options = Options::new(Sides::Engine, jobs)
        .isolated(program)
        .parity(Floor::Asserted);
    let passed = runner::passes_selected(all, &options).unwrap_or_else(|out| panic!("{out}"));
    assert_eq!(cases, passed);
}

/// Each case `parity-differs.txt` lists is a case of a corpus, so no entry outlives its case.
#[test]
fn every_listed_case_is_a_case() {
    let listed = runner::parity_listed().unwrap_or_else(|e| panic!("{e}"));
    assert!(!listed.is_empty(), "parity-differs.txt lists cases");
    let roots = [
        ("scripts/", workspace().join(runner::SCRIPTS)),
        ("conformance/", workspace().join(runner::CONFORMANCE)),
    ];
    let missing: Vec<&str> = (listed.iter().copied())
        .filter(|case| {
            !roots.iter().any(|(prefix, root)| {
                case.strip_prefix(prefix)
                    .is_some_and(|rest| root.join(rest).is_file())
            })
        })
        .collect();
    assert_eq!(Vec::<&str>::new(), missing);
}
