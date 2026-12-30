use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fs::File;
use std::io::Write;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, MutexGuard, PoisonError, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use crate::counter::Counter;
use crate::nodes::{self, Hold, Nodes};
use crate::sdk::Replay;
use crate::sets::{self, Builds};
use crate::step::{self, Cost, Meter, say};
use crate::tree::{self, Pidfd};
use crate::workspace::Workspace;
use crate::{grammar, layers, lint, repo, scope, sdk, signals, size, test};

/// The variable naming the directory of a nightly toolchain with Miri.
const NIGHTLY: &str = "ADTB_NIGHTLY_BIN";

/// A stage of the check.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Stage {
    Fmt,
    Lint,
    Deny,
    Shear,
    Size,
    Layers,
    Repo,
    Docs,
    TreeSitter,
    Loom,
    Miri,
    Clippy,
    Build,
    Tests,
    Damage,
    Sdk,
}

/// The stages that share no build with the tests, each run at once.
const FREE: [Stage; 11] = [
    Stage::Fmt,
    Stage::Lint,
    Stage::Deny,
    Stage::Shear,
    Stage::Size,
    Stage::Layers,
    Stage::Repo,
    Stage::Docs,
    Stage::TreeSitter,
    Stage::Loom,
    Stage::Miri,
];

/// The stages that run what the build stage built once it passes.
const TESTS: [Stage; 3] = [Stage::Tests, Stage::Damage, Stage::Sdk];

/// The stages that build in or run from the workspace's target directory. When they run beside
/// clippy they stop when it fails; otherwise they run after it passes.
const BUILT: [Stage; 4] = [Stage::Build, Stage::Tests, Stage::Damage, Stage::Sdk];

/// The stages with the environment of the check, in which the test binaries are built. Every other
/// one sees only the variables whose values are in a node's key.
const AS_BUILT: [Stage; 2] = [Stage::Clippy, Stage::Build];

/// The flag of `xtask stage clippy` that builds into `clippy` under the target directory.
const OWN_TARGET: &str = "--own-target";

/// The members clippy lints with the test targets alone. Neither ships, and each has the engine or
/// its front end built once more: `adtb-simkit` turns test features on, and the build script of
/// `adtb-codegen-tests` runs the generator. A feature one uses and does not declare is found by
/// building it alone.
const WITH_TESTS: [&str; 2] = ["adtb-codegen-tests", "adtb-simkit"];

/// The nextest slots each damage search test holds.
const DAMAGE_SLOTS: usize = 4;

impl Stage {
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Fmt => "fmt",
            Self::Lint => lint::STEP,
            Self::Deny => "deny",
            Self::Shear => "shear",
            Self::Size => size::STEP,
            Self::Layers => layers::STEP,
            Self::Repo => repo::STEP,
            Self::Docs => "docs",
            Self::TreeSitter => grammar::STEP,
            Self::Loom => "loom",
            Self::Miri => "miri",
            Self::Clippy => "clippy",
            Self::Build => test::BUILD,
            Self::Tests => test::STEP,
            Self::Damage => "damage",
            Self::Sdk => sdk::STEP,
        }
    }

    /// Returns the stage named `name`.
    pub(crate) fn parse(name: &str) -> Result<Self, String> {
        FREE.into_iter()
            .chain([Self::Clippy])
            .chain(BUILT)
            .find(|stage| stage.name() == name)
            .ok_or_else(|| format!("no stage {name}"))
    }
}

/// Download what the stages read from the network, then run every stage of the check, each a process of this program with its output in
/// `check/STAGE.log` under the target directory, and print each stage's result as it ends with the
/// whole output of one that failed. With `revset`, also check the lint allowlist, the size budget and the upward references against those of its base. Skip each node of the node table that a record says passed on the same inputs. With `all`, skip none and replay the corpus through every client. Fails when the download or any stage fails.
pub(crate) fn run(workspace: &Workspace, revset: Option<&str>, all: bool) -> Result<(), String> {
    let hold = Hold::take(workspace)?;
    let base = match revset {
        Some(revset) => {
            let base = base(workspace, revset)?;
            if base.is_none() {
                say(format_args!(
                    "xtask check: no allowlist base: {revset} has no parent commit"
                ))?;
            }
            base
        }
        None => None,
    };
    let logs = workspace.target.join("check");
    let mut times = Times::start(logs.join("times.tsv"));
    std::fs::create_dir_all(&logs)
        .map_err(|e| format!("xtask check: creating {}: {e}", logs.display()))?;
    let suite = workspace.target.join("test.txt");
    std::fs::write(&suite, "xtask check: the suite did not run\n")
        .map_err(|e| format!("xtask check: writing {}: {e}", suite.display()))?;
    sdk::clear(workspace)?;
    let (meter, mut counter) = (Meter::start(), Counter::start());
    let fetched = fetch(workspace);
    let (fetched_cost, count) = (meter.cost(), counter.read());
    drop(counter);
    let word = if fetched.is_ok() { "passed" } else { "failed" };
    times.ended("fetch", word, fetched_cost, count);
    if let Err(e) = fetched {
        times.write()?;
        return Err(e);
    }
    let program =
        std::env::current_exe().map_err(|e| format!("xtask check: no path to xtask: {e}"))?;
    tree::adopt_orphans().map_err(|e| format!("xtask check: {e}"))?;
    signals::block().map_err(|e| format!("xtask check: {e}"))?;
    let nodes = Nodes::plan(workspace, hold, command_lines(workspace), all)?;
    for name in nodes.skipped() {
        times.skipped(name);
    }
    let launch = Launch {
        program,
        root: workspace.root.clone(),
        target: workspace.target.clone(),
        logs,
        base,
        replay: match (all, nodes.runs(nodes::REPLAY)) {
            (true, _) => Replay::All,
            (false, true) => Replay::Sdks,
            (false, false) => Replay::LeftOut("no input of it changed".to_owned()),
        },
        nodes,
        children: Mutex::default(),
    };
    let (sender, ended) = mpsc::channel();
    let ending = AtomicBool::new(false);
    let failed = thread::scope(|s| {
        let launch = &launch;
        let ending = &ending;
        let watcher = s.spawn(move || {
            while !ending.load(Ordering::Acquire) {
                if let Some(signal) = signals::taken() {
                    return launch.interrupt(signal);
                }
            }
            Ok(())
        });
        start_stages(s, launch, &sender);
        drop(sender);
        let ended = collect(workspace, launch, ended, &mut times)?;
        ending.store(true, Ordering::Release);
        (watcher.join()).map_err(|_| "xtask check: the signal watcher panicked".to_owned())??;
        let runs = |stage: &Stage| launch.nodes.runs(stage.name());
        for stage in (BUILT.into_iter()).filter(|s| runs(s) && !ended.stages.contains(s)) {
            say(format_args!("xtask check: {} did not run", stage.name()))?;
            times.unrun(stage.name());
        }
        times.write()?;
        Ok::<_, String>(ended.failed)
    })?;
    let interrupted = launch.children().interrupted;
    if let Some(signal) = interrupted {
        return Err(format!(
            "check interrupted by signal {signal}: every stage running was killed"
        ));
    }
    if failed.is_empty() {
        Ok(())
    } else {
        Err(format!("check failed in {}", failed.join(", ")))
    }
}

/// The wall and CPU times and the instructions of a check, as `check/times.tsv` holds them.
struct Times {
    path: PathBuf,
    started: Instant,
    rows: String,
    counted: Option<u64>,
}

/// Returns `count` in billions, empty when it is none.
fn billions(count: Option<u64>) -> String {
    count.map_or(String::new(), |n| format!("{:.3}", n as f64 / 1e9))
}

impl Times {
    #[expect(
        clippy::disallowed_methods,
        reason = "goes if the check stops recording its wall time"
    )]
    fn start(path: PathBuf) -> Times {
        Times {
            path,
            started: Instant::now(),
            rows: String::new(),
            counted: Some(0),
        }
    }

    /// Add the row of `name`, its last column the billions of user instructions it ran, empty when
    /// `count` is none.
    fn ended(&mut self, name: &str, word: &str, took: Cost, count: Option<u64>) {
        let (wall, cpu) = (took.wall.as_secs_f64(), took.cpu.as_secs_f64());
        self.rows.push_str(&format!(
            "{name}\t{word}\t{wall:.1}\t{cpu:.1}\t{}\n",
            billions(count)
        ));
        self.counted = self.counted.zip(count).map(|(sum, count)| sum + count);
    }

    /// Add the row of a node that did no work, its costs empty.
    fn skipped(&mut self, name: &str) {
        self.rows.push_str(&format!("{name}\tskipped\t\t\t\n"));
    }

    fn unrun(&mut self, name: &str) {
        self.rows.push_str(&format!("{name}\tdid not run\t\t\t\n"));
    }

    /// Write the rows, then the whole check's wall time, the CPU time of every process it waited
    /// for and the sum of the counts, empty when one is.
    fn write(self) -> Result<(), String> {
        let total = self.started.elapsed().as_secs_f64();
        let cpu = step::children_cpu().as_secs_f64();
        let rows = format!(
            "{}total\t\t{total:.1}\t{cpu:.1}\t{}\n",
            self.rows,
            billions(self.counted)
        );
        std::fs::write(&self.path, rows)
            .map_err(|e| format!("xtask check: writing {}: {e}", self.path.display()))
    }
}

/// Start every stage that is no skipped node on threads of `s`, each sending `sender` its result as it ends: clippy beside
/// the build where [`overlap`] allows it, else before it.
fn start_stages<'scope>(
    s: &'scope thread::Scope<'scope, '_>,
    launch: &'scope Launch,
    sender: &mpsc::Sender<Ran>,
) {
    for stage in FREE {
        let sender = sender.clone();
        s.spawn(move || launch.run(stage, &[]).map(|ran| sender.send(ran)));
    }
    match overlap() {
        Some(damage) => {
            let sender_clippy = sender.clone();
            s.spawn(move || {
                launch
                    .run(Stage::Clippy, &[OWN_TARGET.to_owned()])
                    .map(|ran| sender_clippy.send(ran))
            });
            let sender = sender.clone();
            s.spawn(move || {
                let build = launch.run(Stage::Build, &[])?;
                let passed = build.passed();
                sender.send(build).ok()?;
                if passed {
                    let damage = vec!["--test-threads".to_owned(), damage.to_string()];
                    let threads = [Vec::new(), damage, Vec::new()];
                    for (stage, threads) in TESTS.into_iter().zip(threads) {
                        let sender = sender.clone();
                        s.spawn(move || launch.run(stage, &threads).map(|ran| sender.send(ran)));
                    }
                }
                Some(())
            });
        }
        None => {
            let sender = sender.clone();
            s.spawn(move || {
                for stage in [Stage::Clippy, Stage::Build] {
                    let ran = launch.run(stage, &[])?;
                    let passed = ran.passed();
                    sender.send(ran).ok()?;
                    if !passed {
                        return Some(());
                    }
                }
                for stage in TESTS {
                    if let Some(ran) = launch.run(stage, &[]) {
                        sender.send(ran).ok()?;
                    }
                }
                Some(())
            });
        }
    }
}

/// The stages that ended, and the names of those that failed.
struct Ended {
    stages: Vec<Stage>,
    failed: Vec<&'static str>,
}

/// Report each stage of `ended` as it ends, and stop those that depend on one that failed.
fn collect(
    workspace: &Workspace,
    launch: &Launch,
    ended: mpsc::Receiver<Ran>,
    times: &mut Times,
) -> Result<Ended, String> {
    let mut stages = Vec::new();
    let mut failed = Vec::new();
    for ran in ended {
        ran.report()?;
        let part = ran.stage == Stage::Tests && ran.passed() && !launch.skipped_suite().is_empty();
        let word = if part { "partial" } else { ran.word() };
        times.ended(ran.stage.name(), word, ran.took, ran.count);
        if ran.stage == Stage::Clippy && !ran.passed() {
            launch.stop(&BUILT, "clippy failed")?;
        }
        if ran.stage == Stage::Tests && !ran.passed() {
            launch.stop(&[Stage::Sdk], "the suite did not pass")?;
        }
        if let (Stage::Tests, Outcome::Stopped(why)) = (ran.stage, &ran.outcome) {
            mark_stopped(&workspace.target.join("test.txt"), why)?;
        }
        if ran.failed() {
            failed.push(ran.stage.name());
        }
        if ran.passed() {
            let names = match ran.stage {
                Stage::Sdk => vec![nodes::REPLAY],
                Stage::Tests => launch.nodes.suite(),
                stage => vec![stage.name()],
            };
            launch.nodes.passed(workspace, &names)?;
        }
        stages.push(ran.stage);
    }
    Ok(Ended { stages, failed })
}

/// Download the locked dependencies, cargo-deny's advisory database and the crate index entry of
/// every locked crate anew, so no stage downloads or waits on another's download.
fn fetch(workspace: &Workspace) -> Result<(), String> {
    let name = "xtask check: fetch";
    step::run(name, &mut workspace.cargo(&["fetch"]))?;
    let index = workspace.deny_home().join("registry").join("index");
    match std::fs::remove_dir_all(&index) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
            return Err(format!("{name}: removing {}: {e}", index.display()));
        }
        _ => {}
    }
    step::run(name, &mut workspace.deny(&["fetch", "db", "index"]))
}

/// Returns the test threads of the damage search when it runs at once with the suite: in a scope
/// `cargo xtask` made, on at least twice the damage search's slots of cores. The damage search
/// gets a quarter of the cores and at least its slots; the suite keeps a thread for every core.
/// Returns `None` otherwise, and the damage search runs after the suite.
fn overlap() -> Option<usize> {
    scope::own_scope()?;
    let cores = thread::available_parallelism().ok()?.get();
    (cores >= 2 * DAMAGE_SLOTS).then(|| (cores / 4).max(DAMAGE_SLOTS))
}

/// Run `stage` of `workspace` with the standard streams of this process. With `base`, the repository
/// stage checks the lint allowlist, the size stage the budget and the layers stage the upward references
/// against those at that revision.
/// With `threads`, the tests and the damage search run that many test threads. With `own_target`,
/// clippy builds into `clippy` under the target directory. The tests are those of every binary but
/// `skipped`, by their nextest ids. They write the traces
/// and the `sdk` stage replays them as `replay` says.
pub(crate) fn stage(
    workspace: &Workspace,
    stage: Stage,
    base: Option<&str>,
    threads: Option<usize>,
    own_target: bool,
    skipped: &[String],
    replay: &Replay,
) -> Result<(), String> {
    let name = stage.name();
    let threads = test_threads(threads);
    match stage {
        Stage::Clippy => clippy(workspace, name, own_target),
        Stage::Lint => lint::run(workspace, None, false),
        Stage::Build => test::build(workspace).and_then(|output| {
            std::io::stderr()
                .write_all(&output)
                .map_err(|e| format!("{name}: writing cargo's output: {e}"))
        }),
        Stage::Sdk => sdk::run(workspace, replay),
        Stage::Tests => match replay {
            Replay::LeftOut(_) => test::run_built(workspace, &threads, skipped, None, false),
            Replay::All | Replay::Sdks => {
                let (traces, every) = (sdk::traces(workspace), *replay == Replay::All);
                test::run_built(workspace, &threads, skipped, Some(&traces), every)
                    .and_then(|()| sdk::tell_suite_passed(workspace))
            }
        },
        Stage::Fmt | Stage::Deny | Stage::Shear | Stage::Loom | Stage::Miri | Stage::Docs => {
            (commands(workspace, stage)?.iter_mut())
                .try_for_each(|command| step::run(name, command))
        }
        Stage::Damage => step::run(name, damage(workspace).args(&threads)),
        Stage::Size => size::run(workspace, base, false),
        Stage::Layers => layers::run(workspace, base, false),
        Stage::Repo => repo::run(&workspace.root).and_then(|()| match base {
            // The lint is a node, which a new base does not make run.
            Some(base) => lint::allowlist_rises(&workspace.root, base),
            None => Ok(()),
        }),
        Stage::TreeSitter => grammar::run(workspace),
    }
}

/// How a stage starts: this program, the workspace, the directory of the stages' logs, the allowlist base, what
/// the check replays, its nodes and the stages running.
struct Launch {
    program: PathBuf,
    root: PathBuf,
    target: PathBuf,
    logs: PathBuf,
    base: Option<String>,
    replay: Replay,
    nodes: Nodes,
    children: Mutex<Children>,
}

/// The stages running, each a child of this process not yet reaped, and what `stop` did.
#[derive(Default)]
struct Children {
    running: Vec<(Stage, Pidfd)>,
    /// The stages to start no more, each with why.
    stopped: Vec<(Stage, &'static str)>,
    killed: Vec<Stage>,
    /// The signal that interrupted the check, after which no stage starts.
    interrupted: Option<libc::c_int>,
}

/// A stage that ended: its name, its log, its cost and how it ended.
struct Ran {
    stage: Stage,
    log: PathBuf,
    took: Cost,
    /// The user instructions it ran, when they were counted.
    count: Option<u64>,
    outcome: Outcome,
}

impl Children {
    /// Returns why `stage` was stopped first, when it was.
    fn stop_of(&self, stage: Stage) -> Option<&'static str> {
        let named = self.stopped.iter().find(|(stopped, _)| *stopped == stage);
        named.map(|(_, why)| *why)
    }
}

enum Outcome {
    Exited(ExitStatus),
    /// Killed after clippy failed, the suite did not pass or the check was interrupted, as it says.
    Stopped(&'static str),
    /// Did not start, or could not be waited for.
    Lost(String),
}

impl Launch {
    /// Run `stage` in a process of its own with `args`, its output in its log. Returns `None` for a
    /// skipped node, a stage `stop` named and, once the check is interrupted, for each.
    #[expect(
        clippy::disallowed_methods,
        reason = "goes if the check stops reporting each stage's wall time"
    )]
    fn run(&self, stage: Stage, args: &[String]) -> Option<Ran> {
        if !self.nodes.runs(stage.name()) {
            return None;
        }
        let log = self.logs.join(format!("{}.log", stage.name()));
        let started = Instant::now();
        let mut counter = Counter::start();
        let (outcome, cpu) = match self.start(stage, args, &log) {
            Ok(Some((child, exit))) => self.wait(stage, child, &exit),
            Ok(None) => return None,
            Err(e) => (Outcome::Lost(e), Duration::ZERO),
        };
        let wall = started.elapsed();
        Some(Ran {
            stage,
            log,
            took: Cost { wall, cpu },
            count: counter.read(),
            outcome,
        })
    }

    /// Start `stage`, and return it with a second handle on it to wait for its exit.
    fn start(
        &self,
        stage: Stage,
        args: &[String],
        log: &Path,
    ) -> Result<Option<(Child, Pidfd)>, String> {
        let out = File::create(log).map_err(|e| format!("creating {}: {e}", log.display()))?;
        let err = out
            .try_clone()
            .map_err(|e| format!("sharing {}: {e}", log.display()))?;
        let mut command = Command::new(&self.program);
        if !AS_BUILT.contains(&stage) {
            nodes::confine(&mut command);
        }
        match stage {
            Stage::Lint | Stage::Docs | Stage::TreeSitter => {
                command.args(["watch", "--node", stage.name(), "--"]);
                command.arg(&self.program);
            }
            Stage::Tests => self.watch_tests(&mut command, "")?,
            Stage::Damage | Stage::Loom => {
                self.watch_tests(&mut command, &format!(" --node {}", stage.name()))?;
            }
            _ => {}
        }
        command.args(["stage", stage.name(), "--at"]);
        command.args([&self.root, &self.target]);
        if stage == Stage::Tests {
            for binary in self.skipped_suite() {
                command.args(["--skip", binary]);
            }
        }
        if let Some(base) = &self.base {
            command.args(["--base", base]);
        }
        if [Stage::Tests, Stage::Sdk].contains(&stage) {
            command.args(["--replay", &self.replay.arg()]);
        }
        command
            .args(args)
            .stdin(Stdio::null())
            .stdout(out)
            .stderr(err);
        command.process_group(0);
        signals::unblocked(&mut command);
        let mut children = self.children();
        if children.stop_of(stage).is_some() || children.interrupted.is_some() {
            return Ok(None);
        }
        let mut child = command
            .spawn()
            .map_err(|e| format!("{} did not start: {e}", step::shown(&command)))?;
        match Pidfd::open(child.id()).and_then(|held| Ok((held, Pidfd::open(child.id())?))) {
            Ok((held, exit)) => {
                children.running.push((stage, held));
                Ok(Some((child, exit)))
            }
            Err(e) => {
                drop(children);
                let waited = child.wait();
                Err(format!("{e}; the stage then ended: {waited:?}"))
            }
        }
    }

    /// Returns the test binaries the suite leaves out, by their nextest ids.
    fn skipped_suite(&self) -> Vec<&str> {
        let mut suite = self.nodes.suite();
        suite.retain(|name| !self.nodes.runs(name));
        suite
    }

    /// Have nextest under `command` start each test binary by `xtask watch ARGS`.
    fn watch_tests(&self, command: &mut Command, args: &str) -> Result<(), String> {
        let program = self.program.to_str().filter(|path| !path.contains(' '));
        let program = program.ok_or("the path of xtask holds a space or is no UTF-8")?;
        let arch = std::env::consts::ARCH.to_uppercase();
        let runner = format!("CARGO_TARGET_{arch}_UNKNOWN_LINUX_GNU_RUNNER");
        command.env(runner, format!("{program} watch{args} --"));
        Ok(())
    }

    /// Wait for `stage` to exit, take it from the running stages, then reap it. A stage is reaped
    /// only once taken, so `stop` signals no reaped pid.
    fn wait(&self, stage: Stage, mut child: Child, exit: &Pidfd) -> (Outcome, Duration) {
        let exited = exit.exited(-1);
        let (killed, why) = {
            let mut children = self.children();
            children.running.retain(|(running, _)| *running != stage);
            let why = match children.interrupted {
                Some(_) => "the check was interrupted",
                None => children.stop_of(stage).unwrap_or("the check stopped it"),
            };
            (children.killed.contains(&stage), why)
        };
        let (status, cpu) = match step::reap(&mut child) {
            Ok(reaped) => reaped,
            Err(e) => {
                return (
                    Outcome::Lost(format!("waiting for it: {e}")),
                    Duration::ZERO,
                );
            }
        };
        let outcome = match exited {
            _ if killed && !status.success() => Outcome::Stopped(why),
            Ok(_) => Outcome::Exited(status),
            Err(e) => Outcome::Lost(format!("{e}; it then ended: {status}")),
        };
        (outcome, cpu)
    }

    /// Kill each of `stages` with every process under it and start none, for `why`, then print any
    /// process under the check that is still running and is no stage.
    fn stop(&self, stages: &[Stage], why: &'static str) -> Result<(), String> {
        let mut children = self.children();
        (children.stopped).extend(stages.iter().map(|stage| (*stage, why)));
        let mut killed = Vec::new();
        for (stage, held) in children.running.iter().filter(|(s, _)| stages.contains(s)) {
            killed.push(*stage);
            let left = tree::kill(held).map_err(|e| format!("xtask check: stopping: {e}"))?;
            for pid in left {
                say(format_args!(
                    "xtask check: process {pid} under {} survived the kill",
                    stage.name()
                ))?;
            }
        }
        children.killed.extend(killed);
        let stages: Vec<u32> = children.running.iter().map(|(_, held)| held.pid).collect();
        for (pid, name) in tree::adopted().map_err(|e| format!("xtask check: {e}"))? {
            if !stages.contains(&pid) {
                say(format_args!(
                    "xtask check: process {pid} ({name}) runs under the check outside any stage"
                ))?;
            }
        }
        Ok(())
    }

    /// Kill every stage running with every process under it, a stage's process group of its own
    /// included, and start none, for `signal`.
    fn interrupt(&self, signal: libc::c_int) -> Result<(), String> {
        let mut children = self.children();
        children.interrupted = Some(signal);
        let mut killed = Vec::new();
        for (stage, held) in &children.running {
            killed.push(*stage);
            for pid in tree::kill(held).map_err(|e| format!("xtask check: interrupted: {e}"))? {
                say(format_args!(
                    "xtask check: process {pid} under {} survived the kill",
                    stage.name()
                ))?;
            }
        }
        children.killed.extend(killed);
        Ok(())
    }

    fn children(&self) -> MutexGuard<'_, Children> {
        self.children.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// Append to the tests' output in `out` that the run was stopped.
fn mark_stopped(out: &Path, why: &str) -> Result<(), String> {
    std::fs::OpenOptions::new()
        .append(true)
        .open(out)
        .and_then(|mut file| {
            writeln!(
                file,
                "xtask test: stopped, since {why}; this output is partial"
            )
        })
        .map_err(|e| format!("xtask check: marking {}: {e}", out.display()))
}

impl Ran {
    fn passed(&self) -> bool {
        matches!(&self.outcome, Outcome::Exited(status) if status.success())
    }

    fn failed(&self) -> bool {
        !self.passed() && !matches!(self.outcome, Outcome::Stopped(_))
    }

    fn word(&self) -> &'static str {
        match self.outcome {
            Outcome::Exited(status) if status.success() => "passed",
            Outcome::Stopped(_) => "stopped",
            Outcome::Exited(_) | Outcome::Lost(_) => "failed",
        }
    }

    /// Print the stage's result and cost, after its whole output when it failed.
    fn report(&self) -> Result<(), String> {
        let count = (self.count).map_or(String::new(), |_| {
            format!(", {} billion instructions", billions(self.count))
        });
        let (name, took) = (self.stage.name(), format!("{}{count}", self.took));
        let why = match &self.outcome {
            Outcome::Exited(status) if status.success() => {
                return say(format_args!("xtask check: {name} passed in {took}"));
            }
            Outcome::Stopped(why) => {
                return say(format_args!(
                    "xtask check: {name} stopped after {took}, since {why}"
                ));
            }
            Outcome::Exited(status) => status.to_string(),
            Outcome::Lost(e) => e.clone(),
        };
        let output = std::fs::read(&self.log).map_or_else(
            |e| format!("reading {}: {e}\n", self.log.display()),
            |bytes| String::from_utf8_lossy(&bytes).into_owned(),
        );
        say(format_args!(
            "xtask check: {name} failed in {took}: {why}; its output:\n{}",
            output.trim_end()
        ))
    }
}

/// Lint the workspace with every target, then each member but [`WITH_TESTS`] without the test targets,
/// which turn test features on, so what compiles only with one fails the second. With `own_target`, build into `clippy` under the target
/// directory.
fn clippy(workspace: &Workspace, name: &str, own_target: bool) -> Result<(), String> {
    let lint = |args: &[String]| {
        let mut clippy = workspace.cargo(&["clippy"]);
        (clippy.args(args)).args(["--message-format", sets::MESSAGES, "--", "-D", "warnings"]);
        if own_target {
            clippy.env("CARGO_TARGET_DIR", workspace.target.join("clippy"));
        }
        Builds::of(name, &mut clippy)
    };
    let tested = lint(&["--workspace", "--all-targets"].map(str::to_owned))?;
    let apart: Vec<String> = members(workspace)?
        .into_iter()
        .filter(|package| !WITH_TESTS.contains(&package.as_str()))
        .flat_map(|package| ["-p".to_owned(), package])
        .collect();
    let plain = lint(&apart)?;
    plain.featureless(name)?;
    tested.and(plain).judge(name)
}

fn test_threads(threads: Option<usize>) -> Vec<OsString> {
    threads
        .map(|n| vec!["--test-threads".into(), n.to_string().into()])
        .unwrap_or_default()
}

fn damage(workspace: &Workspace) -> Command {
    let mut damage = test::reuse(workspace);
    damage.args(["--profile", "damage"]);
    damage
}

/// Returns the commands `stage` runs one after another, none for a stage that does more.
fn commands(workspace: &Workspace, stage: Stage) -> Result<Vec<Command>, String> {
    Ok(match stage {
        Stage::Fmt => {
            let mut fmt = workspace.fmt();
            fmt.args(["--all", "--check"]);
            vec![fmt]
        }
        Stage::Deny => vec![workspace.deny(&["--offline", "check"])],
        Stage::Shear => vec![workspace.shear()],
        Stage::Loom => loom(workspace),
        Stage::Miri => vec![miri(workspace)?],
        Stage::Docs => docs(workspace),
        _ => Vec::new(),
    })
}

/// Returns the command line of each node: the commands of a stage that is no more than these, else
/// the stage's own, whose code is among the node's inputs. A node that runs test binaries has the
/// command line of their build too.
fn command_lines(workspace: &Workspace) -> BTreeMap<String, String> {
    let mut lines = BTreeMap::new();
    for stage in FREE {
        if let Ok(commands) = commands(workspace, stage) {
            let line = if commands.is_empty() {
                format!("xtask stage {}", stage.name())
            } else {
                commands
                    .iter()
                    .map(step::shown)
                    .collect::<Vec<_>>()
                    .join("\n")
            };
            lines.insert(stage.name().to_owned(), line);
        }
    }
    let build = step::shown(&test::build_command(workspace));
    let mut damage = damage(workspace);
    damage.args(test_threads(overlap()));
    for (name, run) in [
        (nodes::SUITE, test::suite(workspace)),
        (Stage::Damage.name(), damage),
    ] {
        lines.insert(name.to_owned(), format!("{build}\n{}", step::shown(&run)));
    }
    lines.insert(nodes::REPLAY.to_owned(), "xtask stage sdk".to_owned());
    lines
}

/// Returns the lint of adtb-sys under `--cfg adtb_loom`, then the run of the Loom models of the
/// page state word and of waits for a lock, each built into `loom` under the target directory.
fn loom(workspace: &Workspace) -> Vec<Command> {
    let target = workspace.target.join("loom");
    let loom_cargo = |subcommand: &[&str], args: &[&str]| {
        let mut cargo = workspace.cargo(subcommand);
        cargo
            .env("RUSTFLAGS", "--cfg adtb_loom")
            .env("CARGO_TARGET_DIR", &target)
            .args(args);
        cargo
    };
    let lints = ["-p", "adtb-sys", "--all-targets", "--", "-D", "warnings"];
    let models = ["-p", "adtb-sys", "--lib", "loom_tests::"];
    vec![
        loom_cargo(&["clippy"], &lints),
        loom_cargo(&["nextest", "run"], &models),
    ]
}

/// Returns the run of adtb-sys's unit tests under Miri, with the nightly toolchain
/// `ADTB_NIGHTLY_BIN` names.
fn miri(workspace: &Workspace) -> Result<Command, String> {
    let name = Stage::Miri.name();
    let nightly = std::env::var_os(NIGHTLY)
        .map(PathBuf::from)
        .ok_or_else(|| {
            format!(
                "{name}: {NIGHTLY} is unset; the dev shell sets it to a nightly toolchain with Miri"
            )
        })?;
    let path = std::env::var_os("PATH").unwrap_or_default();
    let path =
        std::env::join_paths(std::iter::once(nightly.clone()).chain(std::env::split_paths(&path)))
            .map_err(|e| format!("{name}: {NIGHTLY} cannot join PATH: {e}"))?;
    let cargo = nightly.join("cargo");
    let mut miri = workspace.cargo_of(&cargo, &["miri", "test"]);
    miri.args(["-p", "adtb-sys", "--lib"])
        .env("PATH", path)
        .env("CARGO", &cargo);
    Ok(miri)
}

/// Returns the build of the documentation site and the offline check of its links and fragments.
fn docs(workspace: &Workspace) -> Vec<Command> {
    let mut build = workspace.command("mdbook");
    build.arg("build").arg(&workspace.root);
    let site = workspace.root.join("target/docs-site/html");
    let mut links = workspace.command("lychee");
    links
        .args([
            "--offline",
            "--include-fragments",
            "--no-progress",
            "--root-dir",
        ])
        .arg(&site)
        .arg(&site);
    vec![build, links]
}

/// Returns the names of the workspace members.
fn members(workspace: &Workspace) -> Result<Vec<String>, String> {
    let name = "workspace members";
    let metadata = step::output(
        name,
        workspace
            .cargo(&["metadata"])
            .args(["--format-version", "1", "--no-deps"]),
    )?;
    let metadata: serde_json::Value = serde_json::from_slice(&metadata)
        .map_err(|e| format!("{name}: cargo metadata printed no JSON: {e}"))?;
    let packages = metadata["packages"]
        .as_array()
        .ok_or_else(|| format!("{name}: cargo metadata printed no `packages`"))?;
    (packages.iter())
        .map(|package| package["name"].as_str().map(str::to_owned))
        .collect::<Option<_>>()
        .ok_or_else(|| format!("{name}: a package with no name"))
}

/// Returns the parent of `revset`'s root.
fn base(workspace: &Workspace, revset: &str) -> Result<Option<String>, String> {
    let name = "allowlist base";
    let mut parents = workspace.command("jj");
    parents
        .arg("-R")
        .arg(&workspace.root)
        .args([
            "--ignore-working-copy",
            "--color=never",
            "log",
            "--no-graph",
            "-r",
        ])
        .arg(format!("roots({revset})-"))
        .args(["-T", r#"commit_id ++ "\n""#]);
    let parents = step::output(name, &mut parents)?;
    let parents =
        String::from_utf8(parents).map_err(|e| format!("{name}: jj printed no UTF-8: {e}"))?;
    Ok(parents.lines().next().map(str::to_owned))
}
