use std::path::Path;
use std::process::{Command, Stdio};

use super::{Tree, problems};

const FIX: &str = "put a unit test of foo/mod.rs in foo/tests.rs, declared `#[cfg(test)] mod tests;`, \
     one of a leaf foo.rs in tests/foo.rs beside it, declared `#[cfg(test)] #[path = \"tests/foo.rs\"] mod tests;`, \
     either in an inline `mod tests` when short, and a whole-database test under the member's tests directory";

const UNREAD: &str =
    "a manifest or lock file this stage does not read; an SDK declares no dependency";
const KEYS: &str =
    r#"["description", "engines", "exports", "license", "name", "private", "type", "version"]"#;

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
fn only_tracked_files_are_read_or_held_or_refused() {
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
        ("crates/a/src/x_tests.rs", ""),
        ("crates/a/src/y/z_tests.rs", ""),
        ("crates/a/src/y/tests.rs", ""),
        ("tool/fixture/x_tests.rs", ""),
        ("sdk/a/package.json", r#"{"name": "a", "type": "module"}"#),
        ("sdk/a/long.json", &"1\n".repeat(1501)),
        ("sdk/a/long.ts", &"1\n".repeat(1501)),
        ("sdk/a/most.ts", &"1\n".repeat(1500)),
        ("sdk/a/dash.ts", &String::from('\u{2014}')),
        ("sdk/a/package-lock.json", "{}"),
        ("sdk/a/bun.lockb", ""),
        ("sdk/a/deno.lock", "{}"),
        ("sdk/a/pdm.lock", ""),
        ("sdk/a/pylock.dev.toml", ""),
        ("sdk/a/unheard-of.lock", ""),
        (
            "sdk/b/package.json",
            r#"{"name": "b", "devDependencies": {}}"#,
        ),
        ("sdk/c/package.json", "["),
        ("sdk/c/node_modules/d/index.js", ""),
        ("sdk/c/requirements-dev.txt", ""),
        ("sdk/d/constraints.txt", ""),
        ("sdk/d/environment.yml", ""),
        ("sdk/d/lib/site-packages/e.py", ""),
        ("sdk/d/long.py", &"1\n".repeat(1501)),
        ("sdk/d/plain.py", "# /// scripts\n"),
        ("sdk/d/pyproject.toml", "[project]\n"),
        ("sdk/d/script.py", "# /// script\n# ///\n"),
    ];
    let untracked = [
        ("work/AGENTS.md", "# Work **bold**\n\n`unheld_word`\n"),
        ("scratch/AGENTS.md", "`unheld_word`\n"),
        ("docs/manual/b.md", "# B\n"),
        ("lint/notes.md", "notes_word\n"),
        ("crates/a/src/w_tests.rs", ""),
        (
            "sdk/a/node_modules/typescript/package.json",
            r#"{"dependencies": {}}"#,
        ),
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
            format!("crates/a/src/x_tests.rs: a file named *_tests.rs: {FIX}"),
            format!("crates/a/src/y/z_tests.rs: a file named *_tests.rs: {FIX}"),
            format!("tool/fixture/x_tests.rs: a file named *_tests.rs: {FIX}"),
            format!("sdk/a/bun.lockb: {UNREAD}"),
            "sdk/a/dash.ts: holds an em dash".to_owned(),
            format!("sdk/a/deno.lock: {UNREAD}"),
            "sdk/a/long.ts: 1501 lines, past 1500".to_owned(),
            format!("sdk/a/package-lock.json: {UNREAD}"),
            format!("sdk/a/pdm.lock: {UNREAD}"),
            format!("sdk/a/pylock.dev.toml: {UNREAD}"),
            format!("sdk/a/unheard-of.lock: {UNREAD}"),
            format!("sdk/b/package.json: holds [\"devDependencies\"]; an SDK declares no dependency, and its keys are {KEYS}"),
            "sdk/c/node_modules/d/index.js: an installed package; an SDK has none".to_owned(),
            "sdk/c/package.json: does not read as JSON: EOF while parsing a list at line 1 column 1".to_owned(),
            format!("sdk/c/requirements-dev.txt: {UNREAD}"),
            format!("sdk/d/constraints.txt: {UNREAD}"),
            format!("sdk/d/environment.yml: {UNREAD}"),
            "sdk/d/lib/site-packages/e.py: an installed package; an SDK has none".to_owned(),
            "sdk/d/long.py: 1501 lines, past 1500".to_owned(),
            format!("sdk/d/pyproject.toml: {UNREAD}"),
            "sdk/d/script.py: holds the metadata of a script; an SDK declares no dependency".to_owned(),
        ])
    );
}
