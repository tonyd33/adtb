//! The nodes of a check, each with the files its result depends on. The watcher and the build stage
//! fail a node that reads one its row lacks.

use super::{Input, Node, Table};

/// The crates whose `src` and `tests` no replay is about: the engine below the wire and the
/// simulator. The rest of each, its manifest among it, calls for a replay.
const APART: [&str; 6] = [
    "adtb-exec",
    "adtb-file",
    "adtb-heap",
    "adtb-lang",
    "adtb-sim",
    "adtb-store",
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
const TESTS: [(&str, u32, &[&str]); 18] = [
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
const STORAGE: &str = "adtb-sim::storage";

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
    let test = |id: &str, member: &str| {
        let row = TESTS.iter().find(|(name, _, _)| *name == id);
        let (number, files) = row.map_or((1, &[][..]), |(_, number, files)| (*number, *files));
        let files = files.iter().map(|file| path(file));
        node(id, number, files.chain([links(member)]).collect())
    };
    let mut nodes = vec![
        node(
            "lint",
            1,
            vec![
                path("crates"),
                path("lint"),
                path("xtask"),
                Input::Base("lint/allowlist.toml".to_owned()),
            ],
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
                vec![
                    apart("adtb-shell"),
                    apart("adtb-conformance"),
                    path("crates/adtb-sim/scripts"),
                    path("crates/adtb-sim/tests/scripted"),
                    path("conformance"),
                    path("sdk"),
                    path("xtask"),
                ],
            )
        },
        Node {
            name: "damage".to_owned(),
            ..test(STORAGE, "adtb-sim")
        },
    ];
    let suite = tests.iter().filter(|(id, _)| id != ALWAYS);
    nodes.extend(suite.map(|(id, member)| Node {
        in_suite: true,
        ..test(id, member)
    }));
    Table {
        nodes,
        every_key: EVERY_KEY.map(str::to_owned).to_vec(),
        every_check: EVERY_CHECK.map(str::to_owned).to_vec(),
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
