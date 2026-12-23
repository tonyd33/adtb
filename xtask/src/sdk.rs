//! The `sdk` stage: the conformance corpus exported as traces and replayed through the Rust client
//! against `adtb serve`, then compared with the runs in process; and the TypeScript SDK's edition
//! descriptors, type check and tests.

use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::Command;
use std::thread;
use std::time::Instant;

use crate::step;
use crate::workspace::Workspace;

pub(crate) const STEP: &str = "sdk";

/// Build the binaries the stage runs: the conformance runner with its scripts and the `adtb`
/// binary it serves with, in the test profile.
pub(crate) fn build(workspace: &Workspace) -> Result<(), String> {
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

/// Export every case of the corpus as a trace under `sdk/traces` in the target directory. Replay
/// each through the Rust client and compare what it observed with the run in process, and beside
/// that check the TypeScript SDK. Each step is a process group of its own that is killed once the
/// step ends. Remove the traces once every step passes. Fails when a step fails, its floor
/// included.
pub(crate) fn run(workspace: &Workspace) -> Result<(), String> {
    let runner = workspace.target.join("debug").join("adtb-conformance");
    let traces = workspace.target.join("sdk").join("traces");
    if traces.exists() {
        std::fs::remove_dir_all(&traces)
            .map_err(|e| format!("{STEP}: removing {}: {e}", traces.display()))?;
    }
    let dir = traces
        .to_str()
        .ok_or(format!("{STEP}: a target path that is no UTF-8"))?;
    let corpus = |args: &[&str]| {
        let mut command = Command::new(&runner);
        command.args(args).current_dir(&workspace.root);
        grouped(command)
    };
    corpus(&["--parity", "--export", dir])?;
    let (rust, typescript) = thread::scope(|s| {
        let typescript = s.spawn(|| typescript(workspace, &traces));
        let rust = corpus(&["--parity", "--replay", dir])
            .and_then(|()| corpus(&["--parity", "--compare", dir, "--observed", "rust"]));
        let typescript = (typescript.join())
            .unwrap_or_else(|_| Err(format!("{STEP}: the TypeScript checks panicked")));
        (rust, typescript)
    });
    match (rust, typescript) {
        (Err(rust), Err(typescript)) => return Err(format!("{rust}\n{typescript}")),
        (rust, typescript) => rust.and(typescript)?,
    }
    std::fs::remove_dir_all(&traces)
        .map_err(|e| format!("{STEP}: removing {}: {e}", traces.display()))
}

/// Check the TypeScript SDK: its edition descriptors against `adtb describe`, its types, its unit
/// tests and its end-to-end tests against `adtb serve` with the certificates of `traces`.
fn typescript(workspace: &Workspace, traces: &Path) -> Result<(), String> {
    let root = workspace.root.join("sdk").join("typescript");
    let adtb = workspace.target.join("debug").join("adtb");
    editions(&root.join("editions"), &adtb)?;
    let mut types = Command::new("tsc");
    types.args(["-p", "."]).current_dir(&root);
    grouped(types)?;
    for tests in ["test/unit/*.test.ts", "test/e2e/*.test.ts"] {
        let mut node = Command::new("node");
        node.args(["--test", "--test-reporter=spec", tests])
            .current_dir(&root)
            .env("ADTB_BIN", &adtb)
            .env("ADTB_TLS", traces.join("tls"));
        grouped(node)?;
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
