//! The `sdk` stage: the conformance corpus exported as traces and replayed through the Rust client
//! against `adtb serve`, then compared with the runs in process.

use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::Command;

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

/// Export every case of the corpus as a trace under `sdk/traces` in the target directory, replay
/// each through the Rust client and compare what it observed with the run in process, each step a
/// process group of its own that is killed once the step ends. Remove the traces once every step
/// passes. Fails when a step fails, its floor included.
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
    for args in [
        &["--parity", "--export", dir][..],
        &["--parity", "--replay", dir],
        &["--parity", "--compare", dir, "--observed", "rust"],
    ] {
        grouped(&runner, &workspace.root, args)?;
    }
    std::fs::remove_dir_all(&traces)
        .map_err(|e| format!("{STEP}: removing {}: {e}", traces.display()))
}

/// Run `program ARGS` in `root` as a process group of its own, then kill what is left of the
/// group, whether it passed, failed or could not be waited for.
fn grouped(program: &Path, root: &Path, args: &[&str]) -> Result<(), String> {
    let mut command = Command::new(program);
    command.args(args).current_dir(root).process_group(0);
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
    let status =
        waited.map_err(|e| format!("{STEP}: waiting for {}: {e}", step::shown(&command)))?;
    step::succeeded(STEP, &command, status)
}
