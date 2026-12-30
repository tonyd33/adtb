use std::ffi::OsString;
use std::fs::File;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Stdio};

use crate::listing;
use crate::nodes;
use crate::scope;
use crate::sets::{self, Builds};
use crate::step::{self, say};
use crate::workspace::Workspace;

pub(crate) const STEP: &str = "tests";

/// The stage that builds the test binaries.
pub(crate) const BUILD: &str = "build";

/// Lines of the output printed when it holds no summary.
const TAIL: usize = 20;

/// The first words of nextest's lines for a test that did not pass.
const OUTCOMES: [&str; 5] = ["FAIL", "SIGKILL", "SIGABRT", "SIGSEGV", "TIMEOUT"];

/// Build the test binaries ARGS select with `cargo nextest run --no-run ARGS`, then run
/// `cargo nextest run --no-fail-fast ARGS` with their listing named, its full output in
/// `target/test.txt`, and print the build errors, nextest's summary and the scope's peak memory.
/// When a test fails, remove the check's records of the binaries built.
/// Returns the build's or nextest's result; a failure to record or print the output is printed as
/// a note.
pub(crate) fn run(workspace: &Workspace, args: &[OsString]) -> Result<(), String> {
    let (out, mut log) = create_log(workspace)?;
    let mut build = workspace.cargo(&["nextest", "run"]);
    build
        .args(["--no-run", "--cargo-message-format", "json"])
        .args(args);
    let (status, binaries) = drive(&mut build, &out, &mut log)?;
    if !status.success() {
        return finish(&build, status, "the build failed: ", &out, &mut log);
    }
    let (ids, paths): (Vec<_>, Vec<_>) = binaries.into_iter().unzip();
    write_listing(workspace, &paths)?;
    let mut nextest = workspace.cargo(&["nextest", "run"]);
    nextest
        .args(["--no-fail-fast", "--cargo-message-format", "json"])
        .args(args);
    let ran = record(workspace, nextest, &out, &mut log);
    if ran.is_err() {
        nodes::failed(workspace, &ids)?;
    }
    ran
}

/// Run the test binaries `build` last built with `cargo nextest run --no-fail-fast ARGS`, building
/// none, as `run` does, but for the binaries `skipped` names by their nextest ids, the parity tests writing the
/// trace of each case they send over the wire under `traces` when it is one, and sending every one
/// when `every`.
pub(crate) fn run_built(
    workspace: &Workspace,
    args: &[OsString],
    skipped: &[String],
    traces: Option<&Path>,
    every: bool,
) -> Result<(), String> {
    let (out, mut log) = create_log(workspace)?;
    let mut nextest = suite(workspace);
    nextest.args(args);
    if !skipped.is_empty() {
        let skipped = skipped.iter().map(|id| format!("binary_id(={id})"));
        let skipped = skipped.collect::<Vec<_>>().join(" | ");
        nextest.args(["-E", &format!("not ({skipped})")]);
    }
    if let Some(traces) = traces {
        nextest.env(listing::PARITY_TRACES, traces);
    }
    if every {
        nextest.env(listing::PARITY_EVERY, "1");
    }
    record(workspace, nextest, &out, &mut log)
}

/// Returns the run of every test of the suite in the binaries `build` last built.
pub(crate) fn suite(workspace: &Workspace) -> Command {
    let mut nextest = reuse(workspace);
    nextest.arg("--no-fail-fast");
    nextest
}

/// Returns `cargo nextest run` of the test binaries `build` last built, building none.
pub(crate) fn reuse(workspace: &Workspace) -> Command {
    let built = Built::of(workspace);
    let mut nextest = workspace.command("cargo");
    nextest
        .current_dir(&workspace.root)
        .args(["nextest", "run", "--binaries-metadata"])
        .arg(built.binaries)
        .arg("--cargo-metadata")
        .arg(built.metadata);
    nextest
}

/// Build every test binary of the workspace and each program its tests start, in one graph, with
/// `adtb serve --only-asked`, which the replays of the `sdk` stage serve with. Fails when a member
/// is built for more sets of features than [`Builds::judge`] allows, or from a file a node that
/// links it does not declare. Write nextest's listing of them, the workspace's
/// metadata and the binaries' listing under `test-binaries` in the target directory. Returns
/// cargo's output. On a build failure, write cargo's output to `target/test.txt`, marked as a
/// build failure, and print it.
pub(crate) fn build(workspace: &Workspace) -> Result<Vec<u8>, String> {
    let built = Built::of(workspace);
    let mut list = build_command(workspace);
    let meter = step::Meter::start();
    let listed = list
        .output()
        .map_err(|e| format!("{STEP}: {} did not start: {e}", step::shown(&list)))?;
    say(format_args!(
        "{BUILD}: {}: {}",
        meter.cost(),
        step::shown(&list)
    ))?;
    if !listed.status.success() {
        let out = workspace.target.join("test.txt");
        let mut text = listed.stderr.clone();
        text.extend(format!("xtask test: the build failed: {}\n", listed.status).bytes());
        write(&out, text)?;
        say(String::from_utf8_lossy(&listed.stderr).trim_end())?;
        say(format_args!("output in {}", out.display()))?;
    }
    step::succeeded(STEP, &list, listed.status)?;
    let cargo_metadata = step::output(
        STEP,
        workspace
            .cargo(&["metadata"])
            .args(["--format-version", "1"]),
    )?;
    let mut builds = Builds::default();
    let others = builds.count(BUILD, &listed.stdout)?;
    builds.judge(BUILD)?;
    nodes::built_from(workspace, &builds.sources(BUILD)?)?;
    let [nextest_listing] = others.as_slice() else {
        return Err(format!("{STEP}: nextest wrote no one listing: {others:?}"));
    };
    write_listing(workspace, &listed_binaries(nextest_listing)?)?;
    for (path, bytes) in [
        (&built.binaries, nextest_listing.as_bytes()),
        (&built.metadata, cargo_metadata.as_slice()),
    ] {
        write(path, bytes)?;
    }
    Ok(listed.stderr)
}

/// Returns the path of each test binary, then of each program built beside them, in nextest's
/// listing `text`.
fn listed_binaries(text: &str) -> Result<Vec<String>, String> {
    let listing: serde_json::Value = serde_json::from_str(text)
        .map_err(|e| format!("{STEP}: nextest's listing is no JSON: {e}"))?;
    let lacks = |what: &str| format!("{STEP}: nextest's listing has no `{what}`");
    let path = |value: &serde_json::Value, what| {
        let path = value.as_str().map(str::to_owned);
        path.ok_or_else(|| lacks(what))
    };
    let tests = listing["rust-binaries"].as_object();
    let mut binaries = (tests.ok_or_else(|| lacks("rust-binaries"))?.values())
        .map(|binary| path(&binary["binary-path"], "binary-path"))
        .collect::<Result<Vec<_>, _>>()?;
    let build = &listing["rust-build-meta"];
    let target = path(&build["target-directory"], "target-directory")?;
    let programs = build["non-test-binaries"].as_object();
    for program in (programs.ok_or_else(|| lacks("non-test-binaries"))?.values())
        .flat_map(|of| of.as_array().into_iter().flatten())
        .filter(|program| program["kind"] == "bin-exe")
    {
        binaries.push(format!("{target}/{}", path(&program["path"], "path")?));
    }
    Ok(binaries)
}

/// Returns the build [`build`] makes, which writes nextest's listing and cargo's messages.
pub(crate) fn build_command(workspace: &Workspace) -> Command {
    let mut list = workspace.cargo(&["nextest", "list"]);
    list.args([
        "--workspace",
        "--list-type",
        "binaries-only",
        "--message-format",
        "json",
        "--cargo-message-format",
        sets::MESSAGES,
    ])
    .args(sets::FEATURES);
    list
}

/// The files `build` and `run` write under `test-binaries` in the target directory.
struct Built {
    /// nextest's listing of the test binaries.
    binaries: PathBuf,
    /// The workspace's `cargo metadata`.
    metadata: PathBuf,
    /// The path of each test binary and of each program built beside them, one to a line, which
    /// the test of every test binary's heap cap reads.
    listing: PathBuf,
}

impl Built {
    fn of(workspace: &Workspace) -> Self {
        let dir = workspace.target.join("test-binaries");
        Self {
            binaries: dir.join("binaries.json"),
            metadata: dir.join("cargo-metadata.json"),
            listing: dir.join("listing.txt"),
        }
    }
}

/// Write `binaries`, one to a line, as the listing the test of every test binary's heap cap reads.
fn write_listing(workspace: &Workspace, binaries: &[String]) -> Result<(), String> {
    let listing = Built::of(workspace).listing;
    if let Some(dir) = listing.parent() {
        std::fs::create_dir_all(dir)
            .map_err(|e| format!("{STEP}: creating {}: {e}", dir.display()))?;
    }
    let text: String = binaries
        .iter()
        .map(|binary| format!("{binary}\n"))
        .collect();
    write(&listing, text)
}

fn write(path: &Path, bytes: impl AsRef<[u8]>) -> Result<(), String> {
    std::fs::write(path, bytes).map_err(|e| format!("{STEP}: writing {}: {e}", path.display()))
}

/// Create `target/test.txt`, and return its path and the file.
fn create_log(workspace: &Workspace) -> Result<(PathBuf, File), String> {
    let out = workspace.target.join("test.txt");
    std::fs::create_dir_all(&workspace.target)
        .map_err(|e| format!("{STEP}: creating {}: {e}", workspace.target.display()))?;
    let log = File::create(&out).map_err(|e| format!("{STEP}: creating {}: {e}", out.display()))?;
    Ok((out, log))
}

/// Run `nextest` with the listing of the test binaries named to the test of every test binary's
/// heap cap, its output to `log`, and print the summary, the scope's peak memory and `out`.
fn record(
    workspace: &Workspace,
    mut nextest: Command,
    out: &Path,
    log: &mut File,
) -> Result<(), String> {
    nextest.env(listing::TEST_BINARIES, Built::of(workspace).listing);
    let (status, _) = drive(&mut nextest, out, log)?;
    finish(&nextest, status, "", out, log)
}

/// Run `command`, its standard error and its compiler messages to `log`, printing the errors
/// among them. Returns its exit and the nextest id and the path of each test binary cargo built.
fn drive(
    command: &mut Command,
    out: &Path,
    log: &mut File,
) -> Result<(ExitStatus, Vec<(String, String)>), String> {
    command.stdout(Stdio::piped()).stderr(
        log.try_clone()
            .map_err(|e| format!("{STEP}: sharing {}: {e}", out.display()))?,
    );
    let mut child = command
        .spawn()
        .map_err(|e| format!("{STEP}: {} did not start: {e}", step::shown(command)))?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| format!("{STEP}: nextest has no standard output"))?;
    let copied = copy_messages(BufReader::new(stdout), log);
    let status = child
        .wait()
        .map_err(|e| format!("{STEP}: waiting for nextest: {e}"))?;
    Ok((status, copied?))
}

/// Write `xtask test: WHAT STATUS` to `log`, print the summary in it, the scope's peak memory and
/// `out`. Returns whether `command` succeeded.
fn finish(
    command: &Command,
    status: ExitStatus,
    what: &str,
    out: &Path,
    log: &mut File,
) -> Result<(), String> {
    let reported = writeln!(log, "xtask test: {what}{status}")
        .and_then(|()| log.flush())
        .map_err(|e| format!("{STEP}: writing {}: {e}", out.display()))
        .and_then(|()| report(out));
    if let Err(e) = reported {
        say(format_args!("xtask: {e}"))?;
    }
    if let Some(cgroup) = scope::own_scope() {
        let unit = cgroup.rsplit('/').next().unwrap_or_default();
        match scope::peak_mib(&cgroup) {
            Ok(peak) => say(format_args!("peak {peak} MiB in {unit}"))?,
            Err(e) => say(format_args!("peak unknown in {unit}: {e}"))?,
        }
    }
    say(format_args!("output in {}", out.display()))?;
    step::succeeded(STEP, command, status)
}

/// Write each compiler message cargo prints as JSON to `log` as rustc renders it, and print the
/// errors among them. Any other line goes to `log` as it is. Returns the nextest id and
/// the path of each test binary cargo reports built.
fn copy_messages(stdout: impl BufRead, log: &mut File) -> Result<Vec<(String, String)>, String> {
    let mut binaries = Vec::new();
    for line in stdout.lines() {
        let line = line.map_err(|e| format!("{STEP}: reading nextest's output: {e}"))?;
        let message: serde_json::Value = serde_json::from_str(&line).unwrap_or_default();
        let text = if message["reason"] == "compiler-message" {
            let rendered = message["message"]["rendered"].as_str().unwrap_or_default();
            if message["message"]["level"] == "error" {
                say(rendered.trim_end())?;
            }
            rendered.to_owned()
        } else if message.is_null() {
            format!("{line}\n")
        } else {
            if message["reason"] == "compiler-artifact"
                && message["profile"]["test"] == true
                && let Some(binary) = message["executable"].as_str()
                && let Some(id) = Builds::test_id(STEP, &message)?
            {
                binaries.push((id, binary.to_owned()));
            }
            continue;
        };
        log.write_all(text.as_bytes())
            .map_err(|e| format!("{STEP}: writing the output: {e}"))?;
    }
    Ok(binaries)
}

fn report(out: &Path) -> Result<(), String> {
    let text = std::fs::read_to_string(out)
        .map_err(|e| format!("{STEP}: reading {}: {e}", out.display()))?;
    summary(&text).into_iter().try_for_each(say)
}

/// Returns nextest's summary in `output`: its last line `Summary [` to the end, which lists every
/// test that did not pass. Without one, returns each line of a test that did not pass before the
/// last lines, then the last lines.
fn summary(output: &str) -> Vec<&str> {
    let lines: Vec<&str> = output.lines().collect();
    if let Some(start) = lines
        .iter()
        .rposition(|line| line.trim_start().starts_with("Summary ["))
    {
        return lines[start..].to_vec();
    }
    let tail = lines.len().saturating_sub(TAIL);
    let outcome = |line: &str| {
        line.split_whitespace()
            .next()
            .is_some_and(|word| OUTCOMES.contains(&word))
    };
    lines[..tail]
        .iter()
        .filter(|line| outcome(line))
        .chain(&lines[tail..])
        .copied()
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_summary_runs_from_the_last_summary_line_to_the_end() {
        let output = "\
     Summary [   1.000s] stale
        PASS [   0.001s] (1/3) a one
────────────
     Summary [   2.002s] 3 tests run: 1 passed, 1 failed, 1 timed out
        FAIL [   0.005s] (2/3) a two
     TIMEOUT [   2.002s] (3/3) a three
error: test run failed";
        assert_eq!(
            summary(output),
            [
                "     Summary [   2.002s] 3 tests run: 1 passed, 1 failed, 1 timed out",
                "        FAIL [   0.005s] (2/3) a two",
                "     TIMEOUT [   2.002s] (3/3) a three",
                "error: test run failed",
            ]
        );
    }

    #[test]
    fn without_a_summary_each_test_that_did_not_pass_precedes_the_last_lines() {
        let mut lines = vec![
            "        PASS [   0.001s] (1/9) a one".to_owned(),
            "        FAIL [   0.002s] (2/9) a two".to_owned(),
            "     SIGKILL [   0.003s] (3/9) a three".to_owned(),
            "     SIGABRT [   0.004s] (4/9) a four".to_owned(),
            "     SIGSEGV [   0.005s] (5/9) a five".to_owned(),
            "     TIMEOUT [   0.006s] (6/9) a six".to_owned(),
            "    FAILURES are words in a test's output".to_owned(),
        ];
        let tail: Vec<String> = (0..TAIL).map(|i| format!("line {i}")).collect();
        lines.extend(tail.iter().cloned());
        let output = lines.join("\n");
        let expected: Vec<&str> = lines[1..6]
            .iter()
            .chain(&tail)
            .map(String::as_str)
            .collect();
        assert_eq!(summary(&output), expected);
    }

    #[test]
    fn a_short_output_without_a_summary_prints_whole() {
        let output = "error: no such package\n    FAIL x";
        assert_eq!(summary(output), ["error: no such package", "    FAIL x"]);
    }
}

#[cfg(test)]
mod cap_tests {
    use std::os::unix::process::ExitStatusExt;
    use std::path::Path;
    use std::process::Command;

    use crate::listing;
    use crate::sets;
    use crate::workspace::Workspace;

    /// Returns the paths of the test binaries of `workspace`, and of the programs their build makes,
    /// that do not abort at a one byte cap, building them first unless `ADTB_TEST_BINARIES` names their listing, a path to a line.
    ///
    /// # Panics
    ///
    /// When `cargo nextest list` fails, the named listing does not read, no binary is listed, or
    /// `cargo xtask` started the test and named no listing.
    fn uncapped_test_binaries(workspace: &Workspace) -> Vec<String> {
        let binaries: Vec<String> = match std::env::var_os(listing::TEST_BINARIES) {
            Some(path) => std::fs::read_to_string(&path)
                .unwrap_or_else(|e| {
                    panic!(
                        "{} names {}: {e}",
                        listing::TEST_BINARIES,
                        Path::new(&path).display()
                    )
                })
                .lines()
                .map(str::to_owned)
                .collect(),
            None => {
                assert_eq!(
                    std::env::var_os(listing::UNDER_XTASK),
                    None,
                    "cargo xtask started this test and set no {}",
                    listing::TEST_BINARIES
                );
                let listed = list_command(workspace)
                    .output()
                    .expect("cargo nextest runs");
                assert!(
                    listed.status.success(),
                    "cargo nextest list fails: {}",
                    String::from_utf8_lossy(&listed.stderr)
                );
                super::listed_binaries(&String::from_utf8_lossy(&listed.stdout))
                    .unwrap_or_else(|e| panic!("{e}"))
            }
        };
        assert!(!binaries.is_empty(), "no test binary is listed");
        binaries
            .into_iter()
            .filter(|binary| !aborts_at_one_byte(binary))
            .collect()
    }

    fn list_command(workspace: &Workspace) -> Command {
        let mut list = workspace.cargo(&["nextest", "list"]);
        list.args([
            "--workspace",
            "--list-type",
            "binaries-only",
            "--message-format",
            "json",
            "--cargo-quiet",
        ])
        .args(sets::FEATURES)
        .env_remove("NEXTEST_PROFILE");
        list
    }

    fn aborts_at_one_byte(binary: &str) -> bool {
        Command::new(binary)
            .arg("--list")
            .env("ADTB_TEST_HEAP_CAP", "1")
            .output()
            .expect("the test binary starts")
            .status
            .signal()
            == Some(libc::SIGABRT)
    }

    #[test]
    fn the_nested_list_drops_the_callers_profile() {
        let workspace = Workspace {
            root: "/w".into(),
            target: "/w/target".into(),
        };
        let list = list_command(&workspace);
        let profile = list.get_envs().find(|(name, _)| *name == "NEXTEST_PROFILE");
        assert_eq!(
            profile,
            Some((std::ffi::OsStr::new("NEXTEST_PROFILE"), None))
        );
    }

    #[test]
    fn every_test_binary_has_the_heap_cap() {
        let workspace = Workspace::find().expect("cargo metadata finds the workspace");
        assert_eq!(uncapped_test_binaries(&workspace), Vec::<String>::new());
    }
}
