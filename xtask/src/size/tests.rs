use std::process::Command;

use super::reach::{self, Kind};
use super::*;

/// A scratch workspace under git, removed on drop.
struct Scratch(Workspace);

impl Scratch {
    /// Returns a workspace of `members`, each a directory and whether it is a test-support crate.
    fn new(name: &str, members: &[(&str, bool)]) -> Self {
        let root = std::env::temp_dir().join(format!("xtask-{name}-{}", std::process::id()));
        if root.exists() {
            std::fs::remove_dir_all(&root).expect("a stale scratch tree is removed");
        }
        let tree = Self(Workspace {
            target: root.join("target"),
            root,
        });
        let listed: Vec<String> = members.iter().map(|(dir, _)| format!("{dir:?}")).collect();
        tree.write(
            "Cargo.toml",
            format!(
                "[workspace]\nresolver = \"3\"\nmembers = [{}]\n",
                listed.join(", ")
            ),
        );
        for &(dir, test_support) in members {
            tree.member(dir, test_support);
        }
        let init = Command::new("git")
            .args(["init", "-q"])
            .current_dir(&tree.0.root)
            .status()
            .expect("git starts");
        assert!(init.success(), "git init: {init}");
        tree
    }

    fn write(&self, file: &str, text: impl AsRef<[u8]>) {
        let path = self.0.root.join(file);
        std::fs::create_dir_all(path.parent().expect("a file under a directory"))
            .expect("the scratch tree is written");
        std::fs::write(&path, text).expect("the scratch tree is written");
    }

    fn member(&self, dir: &str, test_support: bool) {
        let name = dir.rsplit('/').next().expect("a member directory");
        let mut manifest =
            format!("[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2024\"\n");
        if test_support {
            manifest.push_str("\n[package.metadata.adtb]\ntest-support = true\n");
        }
        self.write(&format!("{dir}/Cargo.toml"), manifest);
    }

    fn problems(&self) -> Result<Vec<String>, String> {
        problems(&self.0, None, false)
    }

    /// Returns each source the stage counts with its member and budget, and the problems of the
    /// walk.
    fn sources(&self) -> (BTreeMap<String, (String, Kind)>, Vec<String>) {
        let sources = reach::sources(&self.0).expect("the scratch workspace is read");
        let files = sources
            .files
            .into_iter()
            .map(|(file, source)| (file, (source.member, source.kind)))
            .collect();
        (files, sources.problems)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        if let Err(e) = std::fs::remove_dir_all(&self.0.root) {
            eprintln!("the scratch tree {} stays: {e}", self.0.root.display());
        }
    }
}

/// Returns a function of `n` call statements, eleven to a line: `3n + 4` tokens.
fn calls(n: usize) -> String {
    let mut text = String::from("fn f() {\n");
    for line in vec!["g();"; n].chunks(11) {
        text.push_str(&line.join(" "));
        text.push('\n');
    }
    text.push_str("}\n");
    text
}

#[test]
fn every_source_counts_in_the_budget_its_module_tree_gives_whatever_its_name_or_member() {
    let tree = Scratch::new(
        "size-reach",
        &[("crates/a", false), ("crates/s", true), ("xtask", false)],
    );
    tree.write(
        "crates/a/src/lib.rs",
        "mod exec;\nmod x_tests;\n#[cfg(test)]\nmod helpers;\n#[cfg(all(test, loom))]\nmod model;\n\
         #[cfg(any(test, feature = \"t\"))]\nmod armed;\nmod gated;\n\
         #[path = \"../tests/shared.rs\"]\nmod shared;\n#[cfg(test)]\nmod tests {\n    mod deep;\n}\n\
         #[cfg(feature = \"testing\")]\nmod support;\nmod world;\n",
    );
    tree.write(
        "crates/a/src/world.rs",
        "#![cfg(any(test, feature = \"testing\"))]\nmod inner;\n",
    );
    tree.write("crates/a/src/exec.rs", "mod scan;\n");
    tree.write("crates/a/src/gated.rs", "#![cfg(test)]\nmod inner;\n");
    let leaves = [
        "crates/a/build.rs",
        "crates/a/src/exec/scan.rs",
        "crates/a/src/x_tests.rs",
        "crates/a/src/helpers.rs",
        "crates/a/src/model.rs",
        "crates/a/src/armed.rs",
        "crates/a/src/gated/inner.rs",
        "crates/a/src/support.rs",
        "crates/a/src/tests/deep.rs",
        "crates/a/src/world/inner.rs",
        "crates/a/src/orphan.rs",
        "crates/a/tests/shared.rs",
        "crates/a/tests/area/part.rs",
        "crates/a/tests/fixtures/data.rs",
        "crates/s/src/lib.rs",
        "xtask/src/main.rs",
    ];
    for leaf in leaves {
        tree.write(leaf, "fn f() {}\n");
    }
    tree.write("crates/a/tests/area/main.rs", "mod part;\n");
    let (prod, test) = (Kind::Prod, Kind::Test);
    let expected: BTreeMap<String, (String, Kind)> = [
        ("crates/a/build.rs", "crates/a", prod),
        ("crates/a/src/armed.rs", "crates/a", prod),
        ("crates/a/src/exec.rs", "crates/a", prod),
        ("crates/a/src/exec/scan.rs", "crates/a", prod),
        ("crates/a/src/gated.rs", "crates/a", test),
        ("crates/a/src/gated/inner.rs", "crates/a", test),
        ("crates/a/src/helpers.rs", "crates/a", test),
        ("crates/a/src/lib.rs", "crates/a", prod),
        ("crates/a/src/model.rs", "crates/a", test),
        ("crates/a/src/orphan.rs", "crates/a", prod),
        ("crates/a/src/support.rs", "crates/a", test),
        ("crates/a/src/tests/deep.rs", "crates/a", test),
        ("crates/a/src/world.rs", "crates/a", test),
        ("crates/a/src/world/inner.rs", "crates/a", test),
        ("crates/a/src/x_tests.rs", "crates/a", prod),
        ("crates/a/tests/area/main.rs", "crates/a", test),
        ("crates/a/tests/area/part.rs", "crates/a", test),
        ("crates/a/tests/fixtures/data.rs", "crates/a", test),
        ("crates/a/tests/shared.rs", "crates/a", prod),
        ("crates/s/src/lib.rs", "crates/s", test),
        ("xtask/src/main.rs", "xtask", prod),
    ]
    .into_iter()
    .map(|(file, member, kind)| (file.to_owned(), (member.to_owned(), kind)))
    .collect();
    assert_eq!(tree.sources(), (expected, Vec::new()));
}

/// A source holding code under each `cfg` that implies `test` or the feature `testing`, on each
/// kind of node such a `cfg` can remove, beside code under `cfg`s that imply neither.
const GATED: &str = r#"#[cfg(test)]
mod tests {
    fn t() {}
}
#[cfg(feature = "testing")]
fn helper() {}
#[cfg(any(test, feature = "testing"))]
mod world;
#[cfg(all(test, unix))]
use std::fmt;
#[cfg(not(test))]
fn shipped() {}
#[cfg(any(test, unix))]
fn either() {}
#[cfg(feature = )]
fn odd() {}
pub struct S {
    a: u8,
    #[cfg(feature = "testing")]
    b: u8,
    c: u8,
}
pub struct P(u8, #[cfg(test)] u16, u32);
pub enum E {
    A,
    #[cfg(test)]
    B,
    C,
}
impl S {
    #[cfg(test)]
    fn probe(&self) {}
    fn new() -> Self {
        #[cfg(test)]
        let x = 1;
        #[cfg(feature = "testing")]
        println!("x");
        #[cfg(test)]
        g();
        let e = match 1 {
            #[cfg(test)]
            0 => 2,
            _ => 3,
        };
        let v = [1, #[cfg(test)] 2, 3];
        Self { a: 1, #[cfg(feature = "testing")] b: 2, c: e }
    }
}
trait T {
    #[cfg(test)]
    fn hook();
}
"#;

/// `GATED` without the code under a `cfg` that implies `test` or the feature `testing`.
const SHIPPED: &str = r"#[cfg(not(test))]
fn shipped() {}
#[cfg(any(test, unix))]
fn either() {}
#[cfg(feature = )]
fn odd() {}
pub struct S {
    a: u8,
    c: u8,
}
pub struct P(u8, u32);
pub enum E {
    A,
    C,
}
impl S {
    fn new() -> Self {
        let e = match 1 {
            _ => 3,
        };
        let v = [1, 3];
        Self { a: 1, c: e }
    }
}
trait T {
}
";

#[test]
fn code_under_a_cfg_implying_test_or_the_feature_testing_counts_as_test_code_whatever_node_it_is() {
    let members = ["crates/a", "crates/b", "crates/c"].map(|dir| (dir, false));
    let tree = Scratch::new("size-gated", &members);
    let world = "fn w() { g(); }\n";
    tree.write("crates/a/src/lib.rs", GATED);
    tree.write("crates/a/src/world.rs", world);
    tree.write("crates/b/src/lib.rs", SHIPPED);
    let ungated = GATED
        .replace("feature = \"testing\"", "feature = \"other\"")
        .replace("test", "unix");
    tree.write("crates/c/src/lib.rs", ungated);
    tree.write("crates/c/src/world.rs", world);
    let (found, problems) = found(&tree.0).expect("the scratch workspace is measured");
    assert_eq!(problems, Vec::<String>::new());
    let count = |row: &str, member: &str| found.get(row).and_then(|r| r.get(member)).copied();
    let (shipped, whole) = (count("prod", "crates/b"), count("prod", "crates/c"));
    let (Some(shipped), Some(whole)) = (shipped, whole) else {
        panic!("crates/b and crates/c hold production code: {found:?}");
    };
    assert!(whole > shipped, "the test code holds tokens: {found:?}");
    let a = (count("prod", "crates/a"), count("test", "crates/a"));
    assert_eq!(a, (Some(shipped), Some(whole - shipped)), "{found:?}");
    assert_eq!(
        (count("test", "crates/b"), count("test", "crates/c")),
        (None, None)
    );
}

#[test]
fn a_literal_path_or_include_naming_a_file_outside_its_member_or_no_rust_source_fails_naming_it() {
    let tree = Scratch::new("size-escape", &[("crates/a", false)]);
    tree.write(
        "crates/a/src/lib.rs",
        "#[path = \"../../../tools/hidden/script.rs\"]\nmod inner;\n\
         #[path = \"notes.txt\"]\nmod notes;\n\
         #[path = \"../../../tools\"]\nmod deep {\n    mod hidden;\n}\n\
         mod engine {\n    include!(\"engine.in\");\n}\n",
    );
    tree.write("tools/hidden/script.rs", calls(10));
    tree.write("crates/a/src/notes.txt", calls(10));
    tree.write("crates/a/src/engine.in", calls(10));
    let (files, problems) = tree.sources();
    assert_eq!(
        problems,
        [
            "crates/a/src/lib.rs: #[path] of mod inner names \"../../../tools/hidden/script.rs\", outside crates/a: name a source of the member",
            "crates/a/src/lib.rs: #[path] of mod notes names crates/a/src/notes.txt, which is no .rs file: name a Rust source",
            "crates/a/src/lib.rs: #[path] of mod deep names \"../../../tools\", outside crates/a: name a directory of the member",
            "crates/a/src/lib.rs: include! names crates/a/src/engine.in, which is no .rs file: name a Rust source",
            "tools/hidden/script.rs is in no workspace member: move it into one",
        ]
    );
    assert_eq!(files.keys().collect::<Vec<_>>(), ["crates/a/src/lib.rs"]);
}

#[test]
fn a_site_the_stage_cannot_resolve_fails_unless_its_count_is_listed() {
    let tree = Scratch::new("size-unresolved", &[("crates/a", false)]);
    tree.write(
        "crates/a/src/lib.rs",
        "macro_rules! hide {\n    ($n:ident) => {\n        #[path = \"text.in\"]\n        mod $n;\n    };\n}\n\
         hide!(text);\n\
         macro_rules! inc {\n    ($m:ident, $p:literal) => {\n        $m!($p);\n    };\n}\n\
         mod c {\n    inc!(include, \"c.in\");\n}\n\
         #[cfg_attr(all(), cfg_attr(all(), path = \"engine.txt\"))]\nmod engine;\n\
         use std::include as grab;\n\
         cfg_if! {\n    mod quiet;\n}\n\
         pub mod built {\n    include!(concat!(env!(\"OUT_DIR\"), \"/built.rs\"));\n}\n\
         include!(env!(\"GENERATED\"));\n",
    );
    for hidden in ["text.in", "c.in", "engine.txt", "engine.rs", "quiet.rs"] {
        tree.write(&format!("crates/a/src/{hidden}"), "fn f() {}\n");
    }
    tree.write(
        PATH,
        "[prod]\n\"crates/a\" = 100000\n\n[unresolved]\n\
         \"crates/a/src/lib.rs: include!(env ! (\\\"GENERATED\\\"))\" = 1\n\
         \"crates/a/src/lib.rs: macro_rules! gone holds mod\" = 1\n\
         \"crates/a/src/lib.rs: use of include as grab\" = 2\n",
    );
    let unlisted = "sites the size stage cannot resolve, known 0: give include! and #[path] a string literal, outside a cfg_attr, and write mod and include outside macro tokens";
    assert_eq!(
        tree.problems(),
        Ok(vec![
            format!("crates/a/src/lib.rs: cfg_if! holds mod: 1 {unlisted}"),
            format!("crates/a/src/lib.rs: inc! holds include: 1 {unlisted}"),
            format!(
                "crates/a/src/lib.rs: include!(concat ! (env ! (\"OUT_DIR\") , \"/built.rs\")): 1 {unlisted}"
            ),
            "crates/a/src/lib.rs: macro_rules! gone holds mod: 0 sites the size stage cannot resolve, known 1: stale, delete the entry".to_owned(),
            format!("crates/a/src/lib.rs: macro_rules! hide holds mod, path: 1 {unlisted}"),
            format!("crates/a/src/lib.rs: mod engine with a path under cfg_attr: 1 {unlisted}"),
            "crates/a/src/lib.rs: use of include as grab: 1 sites the size stage cannot resolve, known 2: stale, lower the entry to 1".to_owned(),
        ])
    );
}

#[test]
fn a_source_over_the_limit_and_a_member_over_either_budget_fail_whatever_their_layout() {
    let members = [
        "crates/a", "crates/b", "crates/c", "crates/d", "crates/e", "xtask",
    ]
    .map(|dir| (dir, false));
    let tree = Scratch::new("size-budget", &members);
    tree.write("crates/a/src/lib.rs", calls(10));
    tree.write("crates/a/tests/t.rs", calls(3333));
    tree.write("crates/b/src/lib.rs", "fn f() { g(); g(); g(); }\n");
    tree.write("crates/c/src/lib.rs", calls(3334));
    tree.write(
        "crates/d/src/lib.rs",
        "fn a_longer_name() {\n    another_longer_name();\n}\n",
    );
    tree.write("crates/e/src/lib.rs", calls(3333));
    tree.write("xtask/src/main.rs", calls(1));
    tree.write(
        PATH,
        "[prod]\n\"crates/a\" = 34\n\"crates/b\" = 12\n\"crates/c\" = 10006\n\"crates/d\" = 7\n\
         \"crates/e\" = 10003\n\"crates/gone\" = 1\n\n\
         [test]\n\"crates/a\" = 10002\n\n\
         [over]\n\"crates/a/tests/t.rs\" = 10003\n\"crates/b/src/lib.rs\" = 20000\n\
         \"crates/c/src/lib.rs\" = 10005\n\n\
         [bogus]\n\"crates/a\" = 1\n",
    );
    assert_eq!(
        tree.problems(),
        Ok(vec![
            "lint/size.toml: [bogus] is no row of the size budget".to_owned(),
            "crates/b has 13 prod tokens, budget 12: remove code, do not raise the budget"
                .to_owned(),
            "crates/gone has no prod sources, budget 1: delete the entry".to_owned(),
            "xtask has 7 prod tokens, budget 0: remove code, do not raise the budget".to_owned(),
            "crates/a has 10003 test tokens, budget 10002: remove code, do not raise the budget"
                .to_owned(),
            "crates/b/src/lib.rs is within 10000 tokens, entry 20000: delete the entry".to_owned(),
            "crates/c/src/lib.rs has 10006 tokens, over 10000 and its entry 10005: split it, do not raise the entry".to_owned(),
            "crates/e/src/lib.rs has 10003 tokens, over 10000: split it".to_owned(),
        ])
    );
}

#[test]
fn a_source_the_tool_cannot_parse_fails_unless_the_bytes_it_cannot_parse_are_known() {
    let tree = Scratch::new("size-unparsed", &[("crates/a", false)]);
    let unparsed = "fn f() { let s = c\"x\"; g(s); }\n";
    tree.write("crates/a/src/lib.rs", unparsed);
    tree.write("crates/a/src/known.rs", unparsed);
    tree.write("crates/a/src/fixed.rs", "fn f() { g(); }\n");
    tree.write(
        "crates/a/src/open.rs",
        "fn f() { g();\nfn h() { let x = @@ y; }\n",
    );
    tree.write(
        PATH,
        "[prod]\n\"crates/a\" = 44\n\n[unparsed]\n\"crates/a/src/known.rs\" = 3\n\
         \"crates/a/src/fixed.rs\" = 2\n\"crates/a/src/open.rs\" = 2\n",
    );
    assert_eq!(
        tree.problems(),
        Ok(vec![
            "crates/a/src/fixed.rs has 0 bytes under nodes rust-code-analysis-cli cannot parse, known 2: stale, delete the entry".to_owned(),
            "crates/a/src/lib.rs has 3 bytes under nodes rust-code-analysis-cli cannot parse, known 0: their tokens may go uncounted, write syntax it parses".to_owned(),
            "crates/a/src/open.rs has 39 bytes under nodes rust-code-analysis-cli cannot parse, known 2: their tokens may go uncounted, write syntax it parses".to_owned(),
        ])
    );
}

#[test]
fn a_source_the_tool_does_not_measure_is_refused_by_name() {
    let tree = Scratch::new("size-unmeasured", &[("crates/a", false)]);
    tree.write("crates/a/src/lib.rs", "fn f() {}\n");
    tree.write("crates/a/src/stray.rs", b"fn f() {}\n\xff\n");
    tree.write(PATH, "");
    assert_eq!(
        tree.problems(),
        Err("size: rust-code-analysis-cli measured no crates/a/src/stray.rs".to_owned())
    );
}

#[test]
fn an_unknown_line_in_the_listing_of_unparsed_nodes_is_refused() {
    let listing = "In file crates/a/src/lib.rs\n\
                   \u{1b}[34m╰─ \u{1b}[0m{ERROR:65535} from (1, 1) to (1, 2) : c\" \n\
                   \n\
                   ├─ {identifier} from (1, 3) to (1, 4)\n";
    assert_eq!(
        tool::unparsed(listing.as_bytes()),
        Err(
            "size: rust-code-analysis-cli printed \"├─ {identifier} from (1, 3) to (1, 4)\" where it lists ERROR nodes"
                .to_owned()
        )
    );
}
