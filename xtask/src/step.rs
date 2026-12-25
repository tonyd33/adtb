use std::fmt::Display;
use std::io::Write;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

/// Write `line` to standard error.
pub(crate) fn say(line: impl Display) -> Result<(), String> {
    writeln!(std::io::stderr(), "{line}").map_err(|e| format!("writing to standard error: {e}"))
}

/// Run `command` with the standard streams of this process.
pub(crate) fn run(step: &str, command: &mut Command) -> Result<(), String> {
    let status = command
        .status()
        .map_err(|e| format!("{step}: {} did not start: {e}", shown(command)))?;
    succeeded(step, command, status)
}

/// The wall time a command took and the CPU time of its process and of each process under it that
/// its parent waited for.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Cost {
    pub wall: Duration,
    pub cpu: Duration,
}

impl Display for Cost {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let (wall, cpu) = (self.wall.as_secs_f64(), self.cpu.as_secs_f64());
        write!(f, "{wall:.1} s, {cpu:.1} s of CPU")
    }
}

/// The start of a command whose cost is wanted, while this process runs no other.
pub(crate) struct Meter {
    started: Instant,
    cpu: Duration,
}

impl Meter {
    #[expect(
        clippy::disallowed_methods,
        reason = "goes if the stages stop printing each command's wall time"
    )]
    pub(crate) fn start() -> Self {
        Self {
            started: Instant::now(),
            cpu: children_cpu(),
        }
    }

    pub(crate) fn cost(&self) -> Cost {
        Cost {
            wall: self.started.elapsed(),
            cpu: children_cpu().saturating_sub(self.cpu),
        }
    }
}

/// Returns the CPU time of each process this one waited for, and of each under those that its
/// parent waited for.
pub(crate) fn children_cpu() -> Duration {
    // SAFETY: rusage is plain data, valid zeroed.
    let mut usage: libc::rusage = unsafe { std::mem::zeroed() };
    // SAFETY: the pointer names this frame's value.
    unsafe { libc::getrusage(libc::RUSAGE_CHILDREN, std::ptr::from_mut(&mut usage)) };
    let [user, system] = [usage.ru_utime, usage.ru_stime].map(|spent| {
        let [secs, micros] = [spent.tv_sec, spent.tv_usec].map(|n| u64::try_from(n).unwrap_or(0));
        Duration::from_secs(secs) + Duration::from_micros(micros)
    });
    user + system
}

/// Wait for `child`, which exited, and return its status and its CPU time, as [`Cost`] counts it.
///
/// Preconditions:
/// - Any wait another thread makes meanwhile is a call of this function.
pub(crate) fn reap(child: &mut Child) -> std::io::Result<(ExitStatus, Duration)> {
    static ONE: Mutex<()> = Mutex::new(());
    let _one = ONE.lock().unwrap_or_else(PoisonError::into_inner);
    let before = children_cpu();
    let status = child.wait()?;
    Ok((status, children_cpu().saturating_sub(before)))
}

/// Run `command` and return its standard output; its standard error passes through.
pub(crate) fn output(step: &str, command: &mut Command) -> Result<Vec<u8>, String> {
    let output = command
        .stderr(Stdio::inherit())
        .output()
        .map_err(|e| format!("{step}: {} did not start: {e}", shown(command)))?;
    succeeded(step, command, output.status)?;
    Ok(output.stdout)
}

pub(crate) fn succeeded(step: &str, command: &Command, status: ExitStatus) -> Result<(), String> {
    if status.success() {
        Ok(())
    } else {
        Err(format!("{step} failed: {} {status}", shown(command)))
    }
}

/// Returns `command` as the variables other than `PATH` it sets, its program and its arguments,
/// each quoted as Rust quotes a string.
pub(crate) fn shown(command: &Command) -> String {
    let variables = command.get_envs().filter_map(|(name, value)| {
        value
            .filter(|_| name != "PATH")
            .map(|value| format!("{}={:?}", name.to_string_lossy(), value.to_string_lossy()))
    });
    let words = std::iter::once(command.get_program())
        .chain(command.get_args())
        .map(|word| format!("{:?}", word.to_string_lossy()));
    variables.chain(words).collect::<Vec<_>>().join(" ")
}
