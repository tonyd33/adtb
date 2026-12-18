use std::path::Path;
use std::process::{Command, Stdio};

use super::{Tree, problems};

const FIX: &str = "put a unit test in foo/tests.rs, declared `#[cfg(test)] mod tests;` from foo.rs, or in an inline `mod tests` when short, and a whole-database test under the member's tests directory";

fn write(root: &Path, file: &str, text: &str) {
    let path = root.join(file);
    std::fs::create_dir_all(path.parent().expect("a file under a directory"))
        .expect("the scratch checkout is written");
    std::fs::write(&path, text).expect("the scratch checkout is written");
}

fn git(root: &Path, args: &[&str]) {
    let status = Command::new("git")
        .arg("-C")
        .arg(root)
        .args(args)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .expect("git starts");
    assert!(status.success(), "git {args:?}: {status}");
}

#[test]
fn only_tracked_files_are_read_or_held_or_counted() {
    let root = std::env::temp_dir().join(format!("xtask-repo-{}", std::process::id()));
    let tracked = [
        (".gitignore", "/work/\n"),
        (".config/nextest.toml", "[profile.default]\n"),
        ("docs/SUMMARY.md", "- [A](manual/a.md)\n"),
        ("docs/manual/a.md", "# A\n"),
        ("docs/design/c.md", "# C\n"),
        ("lint/CLAUDE.md", "@AGENTS.md\n"),
        (
            "lint/AGENTS.md",
            "# Lint\n\n`rules.toml` holds `held_word`, not `notes_word`; see `work/AGENTS.md`.\n",
        ),
        ("lint/rules.toml", "held_word = 1\n"),
        (
            "Cargo.toml",
            "[workspace]\nmembers = [\"crates/*\", \"tool\"]\n",
        ),
        ("crates/a/Cargo.toml", ""),
        ("crates/a/src/x_tests.rs", ""),
        ("crates/a/src/y/z_tests.rs", ""),
        ("crates/a/src/y/tests.rs", ""),
        ("crates/b/Cargo.toml", ""),
        ("crates/b/src/x_tests.rs", ""),
        ("crates/c/Cargo.toml", ""),
        ("tool/Cargo.toml", ""),
        ("tool/fixture/Cargo.toml", ""),
        ("tool/fixture/x_tests.rs", ""),
        ("crates/loose_tests.rs", ""),
        (
            "lint/layout.toml",
            "[suffixed_tests]\n\"crates/a\" = 2\n\"crates/c\" = 1\n\"tool\" = 2\n",
        ),
    ];
    let untracked = [
        ("work/AGENTS.md", "# Work **bold**\n\n`unheld_word`\n"),
        ("scratch/AGENTS.md", "`unheld_word`\n"),
        ("docs/manual/b.md", "# B\n"),
        ("lint/notes.md", "notes_word\n"),
        ("crates/a/src/w_tests.rs", ""),
    ];
    for (file, text) in tracked.into_iter().chain(untracked) {
        write(&root, file, text);
    }
    git(&root, &["init", "-q"]);
    for (file, _) in tracked {
        git(&root, &["add", "-f", file]);
    }
    let found = Tree::tracked(&root).and_then(|tree| problems(&tree));
    std::fs::remove_dir_all(&root).expect("the scratch checkout is removed");
    assert_eq!(
        found,
        Ok(vec![
            "lint/AGENTS.md: names `work/AGENTS.md`, which the tree does not hold".to_owned(),
            "lint/AGENTS.md: names `notes_word`, which no file under its directory or a path it names holds".to_owned(),
            "docs/SUMMARY.md omits [\"design/c.md\"]".to_owned(),
            format!("crates/loose_tests.rs: a file named *_tests.rs in no workspace member: {FIX}"),
            format!("crates/b: files named *_tests.rs: 1, lint/layout.toml allows 0: {FIX}"),
            "crates/c: files named *_tests.rs: 0, lint/layout.toml lists 1: lower the entry, deleting it at 0".to_owned(),
            "tool: files named *_tests.rs: 1, lint/layout.toml lists 2: lower the entry, deleting it at 0".to_owned(),
        ])
    );
}
