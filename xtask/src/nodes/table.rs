//! The nodes of a check, each with the files its result depends on.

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

/// Returns the table. Raise a node's number to void every record of it.
pub(super) fn table() -> Table {
    let node = |name: &str, number: u32, inputs: Vec<Input>| Node {
        name: name.to_owned(),
        number,
        inputs,
    };
    Table {
        nodes: vec![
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
            node(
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
            ),
        ],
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
