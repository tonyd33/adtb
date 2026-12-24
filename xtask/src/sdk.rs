//! The `sdk` stage: the traces the suite's parity tests write of the conformance corpus, replayed
//! through the Rust, the TypeScript and the Python client against `adtb serve`, then compared with
//! the runs in process; and the SDKs' edition descriptors, and the type check and the tests of each.

use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::thread;
use std::time::Instant;

use crate::step;
use crate::workspace::Workspace;

pub(crate) const STEP: &str = "sdk";

/// Build the binaries the stage runs in the test profile: the conformance runner with its scripts,
/// the `adtb` binary as shipped, and one the replay serves with, which can hold the engine's own
/// work.
pub(crate) fn build(workspace: &Workspace) -> Result<(), String> {
    let mut command = workspace.cargo(&["build"]);
    command.args(["--profile", "test", "-p", "adtb-shell", "--bin", "adtb"]);
    step::run("build", command.args(["--features", "testing"]))?;
    let (built, held) = (workspace.target.join("debug/adtb"), server(workspace));
    std::fs::create_dir_all(home(workspace))
        .and_then(|()| std::fs::copy(&built, &held))
        .map_err(|e| {
            format!(
                "build: copying {} to {}: {e}",
                built.display(),
                held.display()
            )
        })?;
    for (package, features, bin) in [
        (
            "adtb-conformance",
            "test-heap-cap,scripts",
            "adtb-conformance",
        ),
        ("adtb-shell", "", "adtb"),
    ] {
        let mut command = workspace.cargo(&["build"]);
        command.args(["--profile", "test", "-p", package, "--bin", bin]);
        if !features.is_empty() {
            command.args(["--features", features]);
        }
        step::run("build", &mut command)?;
    }
    Ok(())
}

/// Returns the directory the stage keeps its files in.
fn home(workspace: &Workspace) -> PathBuf {
    workspace.target.join("sdk")
}

/// Returns the `adtb` binary the replay serves with, built with its `testing` feature.
fn server(workspace: &Workspace) -> PathBuf {
    home(workspace).join("adtb")
}

/// Returns the directory the suite writes each parity case's trace under.
pub(crate) fn traces(workspace: &Workspace) -> PathBuf {
    home(workspace).join("traces")
}

/// Returns the file whose presence says that the suite passed, and so that no trace comes any
/// more.
fn suite_passed(workspace: &Workspace) -> PathBuf {
    home(workspace).join("suite-passed")
}

/// Remove the traces of an earlier check, its word that the suite passed and its server. Call it
/// before any stage starts.
pub(crate) fn clear(workspace: &Workspace) -> Result<(), String> {
    let home = home(workspace);
    match std::fs::remove_dir_all(&home) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
            Err(format!("{STEP}: removing {}: {e}", home.display()))
        }
        _ => Ok(()),
    }
}

/// Tell the stage that the suite passed. Call it once every test of the suite has.
pub(crate) fn tell_suite_passed(workspace: &Workspace) -> Result<(), String> {
    let told = suite_passed(workspace);
    std::fs::create_dir_all(home(workspace))
        .and_then(|()| std::fs::write(&told, ""))
        .map_err(|e| format!("{STEP}: writing {}: {e}", told.display()))
}

/// Replay each trace the suite writes through the Rust, the TypeScript and the Python client as the
/// suite puts it in place, until the suite passed, and compare what each observed with the run in
/// process. Before the replay of an SDK check the SDK, and after it the types of all the code its
/// generator wrote of the traces' descriptors. Before all check the edition descriptors they share.
/// Each step is a process group of its own that is killed once the step ends.
/// Remove the traces once every step passes. Fails when a step fails, its floor included, and when
/// the suite left out the trace of a case.
///
/// Preconditions:
/// - Whoever runs the suite kills this stage when the suite does not pass, since the replay waits.
pub(crate) fn run(workspace: &Workspace) -> Result<(), String> {
    let runner = workspace.target.join("debug").join("adtb-conformance");
    let traces = traces(workspace);
    let passed = suite_passed(workspace);
    let server = server(workspace);
    let [dir, passed, server] = [&traces, &passed, &server].map(|path| path.to_str());
    let (Some(dir), Some(passed), Some(server)) = (dir, passed, server) else {
        return Err(format!("{STEP}: a target path that is no UTF-8"));
    };
    let corpus = |args: &[&str]| {
        let mut command = Command::new(&runner);
        command.args(args).current_dir(&workspace.root);
        grouped(command)
    };
    corpus(&["certs", dir])?;
    editions(&workspace.root.join("sdk/editions"), &shipped(workspace))?;
    let ended = thread::scope(|s| {
        let python = s.spawn(|| {
            python(workspace, &traces)?;
            let mut replay = python3(workspace);
            replay
                .args(["-m", "tests.corpus.replay"])
                .args(["--traces", dir, "--until", passed, "--adtb", server]);
            grouped(replay)?;
            let mut types = mypy(workspace);
            types
                .args(["--disallow-any-expr", "--follow-imports=silent"])
                .arg(traces.join("generated-python"));
            grouped(types)?;
            corpus(&["--parity", "--compare", dir, "--observed", "python"])
        });
        let typescript = s.spawn(|| {
            typescript(workspace, &traces)?;
            let mut node = Command::new("node");
            node.arg("test/corpus/replay.ts")
                .args(["--traces", dir, "--until", passed, "--adtb", server])
                .current_dir(sources(workspace));
            grouped(node)?;
            let mut types = Command::new("tsc");
            types.args(["-p", dir]).current_dir(sources(workspace));
            grouped(types)?;
            corpus(&["--parity", "--compare", dir, "--observed", "typescript"])
        });
        let replay = [
            "--parity", "--replay", dir, "--until", passed, "--adtb", server,
        ];
        let rust = corpus(&replay)
            .and_then(|()| corpus(&["--parity", "--compare", dir, "--observed", "rust"]));
        let joined = [(typescript, "TypeScript"), (python, "Python")].map(|(checks, name)| {
            (checks.join()).unwrap_or_else(|_| Err(format!("{STEP}: the {name} checks panicked")))
        });
        [rust].into_iter().chain(joined).collect::<Vec<_>>()
    });
    let failed: Vec<_> = ended.into_iter().filter_map(Result::err).collect();
    if !failed.is_empty() {
        return Err(failed.join("\n"));
    }
    clear(workspace)
}

/// Returns the `adtb` binary as shipped.
fn shipped(workspace: &Workspace) -> PathBuf {
    workspace.target.join("debug").join("adtb")
}

/// Returns the directory of the TypeScript SDK.
fn sources(workspace: &Workspace) -> PathBuf {
    workspace.root.join("sdk").join("typescript")
}

/// Check the TypeScript SDK: its types, its unit tests and its end-to-end tests against `adtb serve`
/// with the certificates of `traces`.
fn typescript(workspace: &Workspace, traces: &Path) -> Result<(), String> {
    let root = sources(workspace);
    let mut types = Command::new("tsc");
    types.args(["-p", "."]).current_dir(&root);
    grouped(types)?;
    for tests in ["test/unit/*.test.ts", "test/e2e/*.test.ts"] {
        let mut node = Command::new("node");
        node.args(["--test", "--test-reporter=spec", tests])
            .current_dir(&root)
            .env("ADTB_BIN", shipped(workspace))
            .env("ADTB_TLS", traces.join("tls"));
        grouped(node)?;
    }
    Ok(())
}

/// Returns `mypy --strict` in the directory of the Python SDK, with the cache every run shares.
fn mypy(workspace: &Workspace) -> Command {
    let mut types = Command::new("mypy");
    types
        .args(["--strict", "--cache-dir"])
        .arg(workspace.target.join("mypy"))
        .current_dir(workspace.root.join("sdk").join("python"));
    types
}

/// Returns `python3` in the directory of the Python SDK, writing no bytecode beside the sources.
fn python3(workspace: &Workspace) -> Command {
    let mut python = Command::new("python3");
    python
        .current_dir(workspace.root.join("sdk").join("python"))
        .env("PYTHONDONTWRITEBYTECODE", "1");
    python
}

/// Check the Python SDK as [`typescript`] does the TypeScript one.
fn python(workspace: &Workspace, traces: &Path) -> Result<(), String> {
    let mut types = mypy(workspace);
    types.args(["adtb", "tests"]);
    grouped(types)?;
    for tests in ["tests/unit", "tests/e2e"] {
        let mut python = python3(workspace);
        python
            .args(["-m", "unittest", "discover", "-s", tests, "-t", "."])
            .env("ADTB_BIN", shipped(workspace))
            .env("ADTB_TLS", traces.join("tls"));
        grouped(python)?;
    }
    Ok(())
}

/// Fail unless `dir` holds an edition descriptor and each file of it is the one the program `adtb`
/// writes for the edition the file is named for.
fn editions(dir: &Path, adtb: &Path) -> Result<(), String> {
    let failed = |e: std::io::Error| format!("{STEP}: {}: {e}", dir.display());
    let mut checked = 0;
    for entry in std::fs::read_dir(dir).map_err(failed)? {
        let path = entry.map_err(failed)?.path();
        let edition = (path.file_name().and_then(|name| name.to_str()))
            .and_then(|name| name.strip_suffix(".json"))
            .ok_or_else(|| format!("{STEP}: {} is named for no edition", path.display()))?;
        let held = std::fs::read(&path).map_err(failed)?;
        let args = ["describe", "--edition", edition];
        if step::output(STEP, Command::new(adtb).args(args))? != held {
            return Err(format!(
                "{STEP}: {} differs from what `adtb {}` writes",
                path.display(),
                args.join(" ")
            ));
        }
        checked += 1;
    }
    if checked == 0 {
        return Err(format!("{STEP}: {} holds no edition", dir.display()));
    }
    Ok(())
}

/// Run `command` as a process group of its own, then kill what is left of the group, whether it
/// passed, failed or could not be waited for, and print its wall time.
#[expect(
    clippy::disallowed_methods,
    reason = "goes if the stage stops printing each step's wall time"
)]
fn grouped(mut command: Command) -> Result<(), String> {
    let started = Instant::now();
    command.process_group(0);
    let mut child = command
        .spawn()
        .map_err(|e| format!("{STEP}: {} did not start: {e}", step::shown(&command)))?;
    // SAFETY: siginfo_t is plain data, valid zeroed.
    let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
    // SAFETY: `info` is this frame's; WNOWAIT leaves the child a zombie, so its pid, the group's
    // id, stays taken until the wait below.
    let ended = unsafe {
        libc::waitid(
            libc::P_PID,
            child.id(),
            &mut info,
            libc::WEXITED | libc::WNOWAIT,
        )
    };
    let unwaited = (ended != 0).then(std::io::Error::last_os_error);
    let killed = match libc::pid_t::try_from(child.id()) {
        Ok(group) => {
            // SAFETY: killpg takes no pointers; the group is the one this process made for the
            // child.
            unsafe { libc::killpg(group, libc::SIGKILL) };
            Ok(())
        }
        Err(_) => child.kill(),
    };
    let waited = child.wait();
    if let Some(e) = unwaited.or(killed.err()) {
        return Err(format!("{STEP}: ending {}: {e}", step::shown(&command)));
    }
    step::say(format_args!(
        "{STEP}: {:.1} s: {}",
        started.elapsed().as_secs_f64(),
        step::shown(&command)
    ))?;
    let status =
        waited.map_err(|e| format!("{STEP}: waiting for {}: {e}", step::shown(&command)))?;
    step::succeeded(STEP, &command, status)
}
