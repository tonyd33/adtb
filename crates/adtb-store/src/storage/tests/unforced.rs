//! A loss of power after a process that ended before it forced what it wrote. What the open between
//! them read, and built on it, must outlast the power.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::ops::Range;
use std::time::Duration;

use adtb_sim::{Action, Config, Crash, Match, Outcome, Plan, Sim, SimRuntime};
use adtb_sys::runtime::{Faults, Geometry};
use adtb_testkit::Rng;
use adtb_testkit::crash::{run_process, silence_fatal_panics};
use adtb_testkit::seeds::{assert_reached, share, sweep};

use crate::runtime::{IoError, OpKind};
use crate::storage::backup::restore_file;
use crate::storage::{Finding, HEADER_LEN, OpenError, Options, PageKind, Pager, Pid};
use crate::test_world::backup_with;

const PAGES: usize = 12;
const NAME: &str = "app.adt";
const SOURCE: &str = "first.adt";
const BACKUP: &str = "backup";

/// The transactions the client ran, kept outside the simulated process. Transaction `k` writes `k`
/// to each of its pages.
#[derive(Default)]
struct Client {
    pages: Vec<Pid>,
    /// The transactions that wrote each page, in order.
    wrote: BTreeMap<usize, Vec<u64>>,
    last: u64,
    acknowledged: u64,
    /// Whether an open has shown the file.
    shown: bool,
}

impl Client {
    /// Returns why `shown`, the transaction each page shows, is not the pages after some prefix
    /// of the transactions no shorter than the acknowledged one.
    fn refutes(&self, shown: &[u64]) -> Option<String> {
        let lacking = |(i, &at): (usize, &u64)| {
            let wrote = self.wrote.get(&i)?;
            wrote.iter().copied().find(|&k| k > at)
        };
        let first = shown.iter().enumerate().filter_map(lacking).min()?;
        let last = shown
            .iter()
            .copied()
            .max()
            .unwrap_or(0)
            .max(self.acknowledged);
        (first <= last)
            .then(|| format!("holds or acknowledged {last} and lacks {first}: {shown:?}"))
    }

    /// Forget the transactions past those `shown`, which no open shows any more.
    fn settle(&mut self, shown: &[u64]) {
        let last = shown
            .iter()
            .copied()
            .max()
            .unwrap_or(0)
            .max(self.acknowledged);
        self.acknowledged = last;
        for wrote in self.wrote.values_mut() {
            wrote.retain(|&k| k <= last);
        }
    }
}

fn options(name: &str, segment: u64, every: u64) -> Options {
    Options {
        page_size: 4096,
        segment_size: segment,
        pool_frames: 7,
        max_pages: 4096,
        checkpoint_every: every,
        ..Options::new(name)
    }
}

fn number(page: &[u8]) -> u64 {
    u64::from_le_bytes(page[HEADER_LEN..HEADER_LEN + 8].try_into().unwrap())
}

/// Open the database and hold what it shows against `client`. Returns `None` when there is no file
/// and no open has shown one: the restore that ended before its last force made none. Returns it too
/// when `failing` ops failed the open's first force.
fn shown(
    rt: SimRuntime,
    options: &Options,
    client: &mut Client,
    failing: bool,
) -> Option<Pager<SimRuntime>> {
    let pager = match Pager::open(rt, options) {
        Ok((pager, _)) => pager,
        Err(OpenError::NotFound) if !client.shown => return None,
        Err(OpenError::Io(IoError::Failed)) if failing => return None,
        Err(e) => panic!("open: {e:?}"),
    };
    let numbers: Vec<u64> = (client.pages.iter())
        .map(|&pid| number(&pager.read(pid).unwrap_or_else(|e| panic!("read: {e:?}"))))
        .collect();
    assert_eq!(None, client.refutes(&numbers));
    assert_eq!(Vec::<Finding>::new(), pager.verify().findings);
    client.settle(&numbers);
    client.shown = true;
    Some(pager)
}

fn step(pager: &Pager<SimRuntime>, client: &RefCell<Client>, rng: &mut Rng) {
    let acknowledge = |k| {
        pager.flush_log();
        let mut c = client.borrow_mut();
        c.acknowledged = c.acknowledged.max(k);
    };
    match rng.below(12) {
        0..=6 => {
            let chosen: BTreeSet<usize> = (0..=rng.below(4))
                .map(|_| rng.below(PAGES as u64) as usize)
                .collect();
            let wide = rng.below(3) == 0;
            let (k, pids) = {
                let mut c = client.borrow_mut();
                c.last += 1;
                let k = c.last;
                for &i in &chosen {
                    c.wrote.entry(i).or_default().push(k);
                }
                let pids: Vec<Pid> = chosen.iter().map(|&i| c.pages[i]).collect();
                (k, pids)
            };
            let write = |pages: &mut [&mut [u8]]| {
                for page in pages {
                    let end = if wide { page.len() } else { HEADER_LEN + 8 };
                    for word in page[HEADER_LEN..end].as_chunks_mut::<8>().0 {
                        word.copy_from_slice(&k.to_le_bytes());
                    }
                }
            };
            pager.commit(k, &pids, write).expect("a sound page");
            if rng.below(2) == 0 {
                acknowledge(k);
            }
        }
        7 | 8 => {
            pager.flush_pages(1 + rng.below(3) as usize);
        }
        9 => pager.checkpoint(),
        10 => {
            pager.release_session_log();
            pager.recycle_log();
        }
        _ => {
            let last = client.borrow().last;
            acknowledge(last);
        }
    }
}

/// End the run as the force numbered `n` from now is submitted, before it runs.
fn end_at_force(rt: &SimRuntime, n: u64) {
    let ending = rt.clone();
    let end = Action::Run(Box::new(move || ending.crash_after(Duration::ZERO)));
    let numbered = rt.numbered().kinds().len() as u64;
    rt.arm(Match::kinds([OpKind::Sync, OpKind::SyncDir]));
    rt.plan(Plan::new().at(numbered + n, end));
}

/// Create the database with its pages, as itself or, when `restored`, as a restore of a backup
/// whose process ended before its last force.
fn made(sim: &mut Sim, options: &Options, restored: bool) -> Vec<Pid> {
    let mut pages = Vec::new();
    let first = Options {
        name: if restored { SOURCE } else { NAME }.to_owned(),
        ..options.clone()
    };
    let outcome = sim.run(|rt| {
        let pager = Pager::create(rt, &first).expect("create");
        let page = |_| {
            pager
                .allocate(1, PageKind::HeapSlotted, 7)
                .expect("allocate")
        };
        pages = (0..PAGES).map(page).collect();
        pager.flush_log();
        if restored {
            backup_with(&pager, BACKUP, &mut |_, _| true).expect("back up");
        }
        pager.close();
    });
    assert_eq!(Outcome::Finished, outcome);
    if restored {
        let restore = |rt: SimRuntime| {
            restore_file(&rt, BACKUP, NAME, &options.log_dir()).expect("restore");
        };
        let mut twin = Sim::with_files(1, Config::default(), sim.files());
        let forces = twin.counted(Match::kinds([OpKind::Sync, OpKind::SyncDir]));
        assert_eq!(Outcome::Finished, twin.run(restore));
        sim.set_crash(Crash::Process);
        let outcome = sim.run(|rt| {
            end_at_force(&rt, forces.get() - 1);
            restore(rt);
        });
        assert_eq!(Outcome::Crashed, outcome, "the restore's last force");
    }
    pages
}

/// Space: seeds x rounds of one process, whose every end is drawn to take the process or the
/// power, at a drawn force or a drawn instant, with one op in 500 failing in half the seeds; four
/// segment sizes and three checkpoint thresholds; a file created or restored.
#[test]
fn a_file_outlasts_a_loss_of_power_whatever_ended_the_processes_before() {
    const SEEDS: Range<u64> = 0..80;
    const ROUNDS: usize = 6;
    silence_fatal_panics();
    let (mut turns, mut at_force, mut restores, mut commits) = (0, 0, 0, 0);
    let mut failed = Vec::new();
    'seeds: for seed in sweep(SEEDS) {
        let mut rng = Rng::new(seed);
        let quiet = Faults {
            torn_p: 0.5,
            geometry: Geometry::sectors(512),
            ..Faults::none(512)
        };
        let faults = Faults {
            fail_p: if seed % 2 == 0 { 0.0 } else { 0.002 },
            ..quiet
        };
        let mut sim = Sim::new(
            seed,
            Config {
                faults: quiet,
                ..Config::default()
            },
        );
        let segment = [4096, 8192, 16384, 65536][rng.below(4) as usize];
        let every = [8192, 65536, 64 << 20][rng.below(3) as usize];
        let options = options(NAME, segment, every);
        let restored = rng.below(4) == 0;
        restores += usize::from(restored);
        let client = RefCell::new(Client {
            pages: made(&mut sim, &options, restored),
            ..Client::default()
        });
        let mut before = Crash::Power;
        for round in 0..=ROUNDS {
            let last = round == ROUNDS;
            let crash = [Crash::Process, Crash::Power][rng.below(2) as usize];
            let force = (rng.below(3) > 0).then(|| rng.below(24));
            let span = [3, 20, 60, 200][rng.below(4) as usize];
            let after = Duration::from_micros(1 + rng.below(span * 1000));
            sim.set_faults(if last { quiet } else { faults });
            sim.set_crash(crash);
            let run = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                run_process(
                    &mut sim,
                    Box::new(|rt| {
                        match force {
                            _ if last => {}
                            Some(n) => end_at_force(&rt, n),
                            None => rt.crash_after(after),
                        }
                        let pager = shown(
                            rt,
                            &options,
                            &mut client.borrow_mut(),
                            !last && faults.fail_p > 0.0,
                        );
                        let Some(pager) = pager.filter(|_| !last) else {
                            return;
                        };
                        for _ in 0..400 {
                            step(&pager, &client, &mut rng);
                        }
                    }),
                )
            }));
            if let Err(why) = run {
                let why = why.downcast_ref::<String>().cloned();
                failed.push(format!(
                    "seed {seed} round {round} after {before:?}: {why:?}"
                ));
                continue 'seeds;
            }
            turns += usize::from(before == Crash::Process && crash == Crash::Power);
            at_force += usize::from(force.is_some());
            before = crash;
        }
        commits += client.borrow().last;
    }
    assert_eq!(Vec::<String>::new(), failed);
    for (what, count, floor) in [
        (
            "losses of power right after an end of the process",
            turns,
            60,
        ),
        ("ends at a force", at_force, 200),
        ("files restored by a process that ended", restores, 6),
        ("commits", commits as usize, 1100),
    ] {
        assert_reached(what, count, share(SEEDS, floor));
    }
}

/// Space: each force an open makes of the log it keeps and of its names, failed. The open answers
/// the failure with no file left open, and the next open serves the file.
#[test]
fn an_open_answers_a_failed_first_force_and_the_next_serves_the_file() {
    let options = options(NAME, 4096, 64 << 20);
    let mut sim = Sim::new(1, Config::default());
    made(&mut sim, &options, false);
    let files = sim.files();
    let segments = files.keys().filter(|p| p.contains("-log/")).count() as u64;
    for n in 0..segments + 2 {
        let mut sim = Sim::with_files(1, Config::default(), files.clone());
        let outcome = sim.run(|rt| {
            rt.arm(Match::kinds([OpKind::Sync, OpKind::SyncDir]));
            rt.plan(Plan::new().at(n, Action::Fail(IoError::Failed)));
            let failed = Pager::open(rt.clone(), &options).err();
            assert_eq!(Some(OpenError::Io(IoError::Failed)), failed, "force {n}");
            assert_eq!(0, rt.files_open(), "force {n}");
            rt.disarm();
            let (pager, _) = Pager::open(rt, &options).expect("the next open");
            assert_eq!(Vec::<Finding>::new(), pager.verify().findings, "force {n}");
        });
        assert_eq!(Outcome::Finished, outcome, "force {n}");
    }
}
