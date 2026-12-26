//! The nodes of a check, each with the files its result depends on. The watcher and the build stage
//! fail a node that reads one its row lacks.

use super::{Input, Node, Table};
use crate::sets;

/// The sources no replay is about: the engine below the wire, the simulator and, of `adtb`, what
/// decides which rows or which refusal a call answers with but not the form a client is sent. Any
/// other source of the crates a replay links calls for one, a new module of `api` among them.
const APART: [&str; 46] = [
    "crates/adtb-exec/src",
    "crates/adtb-file/src",
    "crates/adtb-heap/src",
    "crates/adtb-lang/src",
    "crates/adtb-sim/src",
    "crates/adtb-store/src",
    "crates/adtb/src/AGENTS.md",
    "crates/adtb/src/CLAUDE.md",
    "crates/adtb/src/api/apply.rs",
    "crates/adtb/src/api/arrows.rs",
    "crates/adtb/src/api/backup.rs",
    "crates/adtb/src/api/chain.rs",
    "crates/adtb/src/api/compact",
    "crates/adtb/src/api/dump.rs",
    "crates/adtb/src/api/expiry.rs",
    "crates/adtb/src/api/failed_open.rs",
    "crates/adtb/src/api/file.rs",
    "crates/adtb/src/api/host.rs",
    "crates/adtb/src/api/instances.rs",
    "crates/adtb/src/api/ledger.rs",
    "crates/adtb/src/api/load.rs",
    "crates/adtb/src/api/maintenance.rs",
    "crates/adtb/src/api/metrics.rs",
    "crates/adtb/src/api/migrate.rs",
    "crates/adtb/src/api/quota.rs",
    "crates/adtb/src/api/reads.rs",
    "crates/adtb/src/api/registered/past.rs",
    "crates/adtb/src/api/registered/plans.rs",
    "crates/adtb/src/api/registered/readers.rs",
    "crates/adtb/src/api/reindex.rs",
    "crates/adtb/src/api/server/tests",
    "crates/adtb/src/api/settings.rs",
    "crates/adtb/src/api/sized.rs",
    "crates/adtb/src/api/stop.rs",
    "crates/adtb/src/api/testing.rs",
    "crates/adtb/src/api/tests",
    "crates/adtb/src/api/vacuuming.rs",
    "crates/adtb/src/api/verify.rs",
    "crates/adtb/src/api/windows.rs",
    "crates/adtb/src/catalog",
    "crates/adtb/src/delta",
    "crates/adtb/src/sequence.rs",
    "crates/adtb/src/testing",
    "crates/adtb/src/tests",
    "crates/adtb/src/verify",
    "crates/adtb/src/write",
];

/// The sources under those of [`APART`] that decide a form a client is sent: the wire type of each
/// type, and the type of the rows a violated constraint reports.
const FORMS: [&str; 2] = [
    "crates/adtb/src/catalog/wire_type.rs",
    "crates/adtb/src/write/violation.rs",
];

/// The test binaries that write the traces the replays read.
const WRITERS: [&str; 2] = ["adtb-conformance::conformance", "adtb-sim::scripted"];

/// What every node depends on, whichever node also declares it: the toolchain, the locked crates,
/// the profiles and features of the build and the runner's configuration.
const EVERY_KEY: [&str; 8] = [
    ".cargo",
    ".config",
    "Cargo.lock",
    "Cargo.toml",
    "devenv.lock",
    "devenv.nix",
    "devenv.yaml",
    "rust-toolchain.toml",
];

/// The files that only stages of every check read, and what no stage reads.
const EVERY_CHECK: [&str; 8] = [
    ".github",
    "AGENTS.md",
    "CLAUDE.md",
    "LICENSE",
    "README.md",
    "deny.toml",
    "flake.nix",
    "nix",
];

/// The test binaries that read files of the checkout outside what they link, each with its
/// number and these. Every other one has the number 1. xtask's own is no node: its heap cap test
/// starts every binary, so it runs in every check.
const TESTS: [(&str, u32, &[&str]); 19] = [
    ("adtb", 1, &["conformance", "crates"]),
    ("adtb-codegen-tests", 1, &["docs/manual"]),
    ("adtb-codegen-tests::calls", 1, &["docs/manual"]),
    ("adtb-codegen-tests::pages", 1, &["docs/manual"]),
    (
        "adtb-conformance::conformance",
        1,
        &["conformance", "docs/spec"],
    ),
    ("adtb-heap", 1, &["crates/adtb", "crates/adtb-exec"]),
    ("adtb-heap-cap::cap", 1, &["crates"]),
    (
        "adtb-lang",
        1,
        &[
            "conformance/queries/15-unused-deref.test",
            "docs/spec/interop.md",
            "docs/spec/prelude.md",
            "docs/spec/semantics.md",
            "docs/spec/typing.md",
        ],
    ),
    ("adtb-lang::docs_site", 1, &["tools/docs-site"]),
    ("adtb-lang::spec_corpus", 1, &["docs/spec"]),
    ("adtb-shell::manual", 1, &["docs/manual"]),
    (
        "adtb-shell::shell",
        1,
        &["crates/adtb-codegen-tests/fixtures"],
    ),
    ("adtb-sim::export", 1, &["conformance"]),
    (
        "adtb-sim::server",
        1,
        &[
            "crates/adtb-lang/tests/pinned-keys",
            "crates/adtb-lang/tests/pinned-revert",
            "docs/spec/catalog.md",
            "docs/spec/wire.md",
            "sdk/malformed.json",
        ],
    ),
    ("adtb-store", 1, &["docs/design/storage.md"]),
    (
        "adtb-testkit::differential",
        1,
        &["conformance", "docs/spec"],
    ),
    ("adtb-testkit::front_fuzz", 1, &["docs/spec"]),
    ("adtb-testkit::soundness", 1, &["conformance", "docs/spec"]),
    (
        "adtb-tree-sitter::grammar",
        1,
        &["conformance", "docs/spec", "tools/tree-sitter-adtb"],
    ),
];

pub(super) const ALWAYS: &str = "xtask::bin/xtask";

/// The binary the damage profile runs.
pub(super) const STORAGE: &str = "adtb-sim::storage";

pub(super) const DAMAGE: &str = "damage";

/// The number of the lint, which voids the results it holds as well.
pub(super) const LINT: u32 = 1;

/// Returns the table, `tests` being the test binaries of the workspace, each with its member. Raise
/// a node's number to void every record of it.
pub(super) fn table(tests: Vec<(String, String)>) -> Table {
    let node = |name: &str, number: u32, inputs: Vec<Input>| Node {
        name: name.to_owned(),
        number,
        inputs,
        needs: Vec::new(),
        in_suite: false,
    };
    let binary = |id: &str, member: &str| {
        let row = TESTS.iter().find(|(name, _, _)| *name == id);
        let (number, files) = row.map_or((1, &[][..]), |(_, number, files)| (*number, *files));
        let files = files.iter().map(|file| path(file));
        node(id, number, files.chain([links(member)]).collect())
    };
    let mut nodes = vec![
        node(
            "lint",
            LINT,
            vec![path("crates"), path("lint"), path("xtask")],
        ),
        node(
            "docs",
            1,
            vec![path("book.toml"), path("docs"), path("tools/docs-site")],
        ),
        node(
            "tree-sitter",
            1,
            vec![path("tools/tree-sitter-adtb"), path("xtask")],
        ),
        node("loom", 1, vec![links("adtb-sys"), path("clippy.toml")]),
        node("miri", 1, vec![links("adtb-sys")]),
        Node {
            needs: WRITERS.map(str::to_owned).to_vec(),
            ..node(
                super::REPLAY,
                1,
                FORMS
                    .map(path)
                    .into_iter()
                    .chain([
                        apart("adtb-shell"),
                        apart("adtb-conformance"),
                        path("crates/adtb-sim/scripts"),
                        path("crates/adtb-sim/tests/scripted"),
                        path("conformance"),
                        path("sdk"),
                        path("xtask"),
                    ])
                    .collect(),
            )
        },
        Node {
            name: DAMAGE.to_owned(),
            ..binary(STORAGE, "adtb-sim")
        },
    ];
    let suite = tests.iter().filter(|(id, _)| id != ALWAYS);
    nodes.extend(suite.map(|(id, member)| Node {
        in_suite: true,
        ..binary(id, member)
    }));
    Table {
        nodes,
        every_key: EVERY_KEY.map(str::to_owned).to_vec(),
        every_check: EVERY_CHECK.map(str::to_owned).to_vec(),
        features: &sets::FEATURES,
    }
}

fn path(path: &str) -> Input {
    Input::Path(path.to_owned())
}

fn links(member: &str) -> Input {
    Input::Links {
        member: member.to_owned(),
        apart: Vec::new(),
    }
}

fn apart(member: &str) -> Input {
    Input::Links {
        member: member.to_owned(),
        apart: APART.map(str::to_owned).to_vec(),
    }
}
