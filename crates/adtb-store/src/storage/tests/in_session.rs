//! Recycling the log within one open: once the open's readers of the log have run, each cycle of
//! the checkpointer that finds a whole segment below the floor recycles.

use crate::testing::Probe;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::runtime::{Done, IoError, Op, OpKind, Runtime, Threads};
use crate::steps::{Checkpoint, Step};
use crate::storage::Bitmapped;
use crate::storage::order::ordered_for_test;
use crate::storage::{
    self, Damage, Finding, HEADER_LEN, Lsn, Options, PageError, PageKind, Pager, Pid, Quarantine,
    Unarmed, Uncheckable,
};
use crate::test_world as harness;
use adtb_sim::{Action, Config, Match, Plan, Sim, SimRuntime};
use adtb_testkit::damage::{DataFile, Files};
use adtb_testkit::search::each_crash_image;
use adtb_testkit::{common, profile};

const PAGER: DataFile = DataFile::new(harness::NAME, harness::PAGE);

const SEGMENT: u64 = 64 * 1024;
const EVERY: u64 = 128 * 1024;
/// The most log forced between two checkpoints of these loads: the threshold, and at most half a
/// threshold the load logs while a cycle runs.
const INTERVAL: u64 = EVERY + EVERY / 2;

fn options(atomic: bool) -> Options {
    Options {
        segment_size: SEGMENT,
        checkpoint_every: EVERY,
        atomic_page_writes: atomic,
        ..harness::options(16)
    }
}

/// Returns a closed file of `n` data pages whose log runs past three segments, and the pages.
fn created(n: usize, atomic: bool) -> (Sim, Vec<Pid>) {
    let mut sim = Sim::new(3, Config::default());
    let mut pages = Vec::new();
    harness::finished(&mut sim, |rt| {
        let pager = Pager::create(rt, &options(atomic)).unwrap();
        pages = (0..n)
            .map(|_| pager.allocate(1, PageKind::HeapSlotted, 7).unwrap())
            .collect();
        load(&pager, &pages, 3 * SEGMENT);
        pager.close();
    });
    (sim, pages)
}

/// Open the file of `sim`, run `body` on it and close it. Returns what `body` returns.
fn session<T>(
    sim: &mut Sim,
    atomic: bool,
    body: impl FnOnce(&Pager<SimRuntime>, &SimRuntime) -> T,
) -> T {
    let mut out = None;
    harness::finished(sim, |rt| {
        let (pager, _) = Pager::open(rt.clone(), &options(atomic)).unwrap();
        out = Some(body(&pager, &rt));
        pager.close();
    });
    out.unwrap()
}

fn put<R: Runtime>(pager: &Pager<R>, pid: Pid, value: u64) {
    pager
        .update(&[pid], |p| {
            p[0][HEADER_LEN..HEADER_LEN + 8].copy_from_slice(&value.to_le_bytes());
        })
        .unwrap();
    pager.flush_log();
}

fn value_of<R: Runtime>(pager: &Pager<R>, pid: Pid) -> u64 {
    let page = pager.read(pid).unwrap();
    u64::from_le_bytes(page[HEADER_LEN..HEADER_LEN + 8].try_into().unwrap())
}

/// Write the pages of `pages` in turn, each forced, until the log has grown by `bytes`. Returns
/// the last value written to each.
fn load<R: Runtime>(pager: &Pager<R>, pages: &[Pid], bytes: u64) -> BTreeMap<Pid, u64> {
    let start = Probe::of(pager).appended().get();
    let mut written = BTreeMap::new();
    for n in 0.. {
        if Probe::of(pager).appended().get() >= start + bytes {
            break;
        }
        let pid = pages[n % pages.len()];
        put(pager, pid, n as u64 + 1);
        written.insert(pid, n as u64 + 1);
    }
    written
}

/// Write as [`load`] does, letting the checkpointer run a cycle after each half threshold of log.
fn paced(pager: &Pager<SimRuntime>, rt: &SimRuntime, pages: &[Pid], bytes: u64) {
    let start = Probe::of(pager).appended().get();
    while Probe::of(pager).appended().get() < start + bytes {
        load(pager, pages, EVERY / 2);
        settle(rt);
    }
}

/// Returns the first LSN of each segment the log directory holds now.
fn listed(rt: &SimRuntime, atomic: bool) -> Vec<u64> {
    let mut io = rt.io();
    let dir = options(atomic).log_dir();
    let listed = common::complete(rt, &mut io, Op::List { dir }).result;
    let Ok(Done::Listed(paths)) = listed else {
        panic!("{listed:?}");
    };
    let mut bases: Vec<u64> = paths
        .iter()
        .map(|p| u64::from_str_radix(p.rsplit_once('/').unwrap().1, 16).unwrap())
        .collect();
    bases.sort_unstable();
    bases
}

fn segment_of(lsn: u64) -> u64 {
    lsn - lsn % SEGMENT
}

/// Sleep long enough for the checkpointer to finish a cycle it is due.
fn settle(rt: &SimRuntime) {
    common::sleep(rt, Duration::from_secs(1));
}

/// Returns the checkpoint at whose segment, less one segment, the log a sample sees must start,
/// given `named`, the checkpoints the file header named so far in order. A cycle removes what lies
/// before the batch of the redo LSN of the checkpoint before its own, and that redo LSN is at or
/// past the checkpoint before that one. A sample between a cycle's checkpoint and its removal
/// sees the floor of the cycle before.
fn oldest_kept(named: &[u64]) -> Option<u64> {
    named.iter().rev().nth(3).copied()
}

fn long_session_keeps_its_log_bounded(atomic: bool) {
    let (mut sim, pages) = created(64, atomic);
    let (wrote, retained, named, start, last) = session(&mut sim, atomic, |pager, rt| {
        storage::recycle_at_open(pager, None);
        let start = Probe::of(pager).appended().get();
        let mut named: Vec<u64> = vec![Probe::of(pager).checkpoint().get()];
        let mut retained = 0;
        let mut wrote = BTreeMap::new();
        let mut n = 0u64;
        while Probe::of(pager).appended().get() < start + 40 * EVERY {
            let pid = pages[n as usize % pages.len()];
            n += 1;
            put(pager, pid, n);
            wrote.insert(pid, n);
            if !n.is_multiple_of(8) {
                continue;
            }
            let checkpoint = Probe::of(pager).checkpoint().get();
            if named.last() != Some(&checkpoint) {
                named.push(checkpoint);
            }
            let first = listed(rt, atomic)[0];
            if let Some(floor) = oldest_kept(&named) {
                assert!(
                    first + SEGMENT >= segment_of(floor),
                    "atomic {atomic}: first segment {first:#x}, checkpoints {named:x?}"
                );
            }
            retained = retained.max(Probe::of(pager).appended().get() - first);
        }
        named.push(Probe::of(pager).appended().get());
        (wrote, retained, named, start, listed(rt, atomic)[0])
    });
    assert!(
        last >= start + 30 * EVERY,
        "atomic {atomic}: the log of this open was not recycled: first segment {last:#x}, open at \
         {start:#x}"
    );
    let longest = named[1..].windows(2).map(|w| w[1] - w[0]).max().unwrap();
    assert!(
        longest <= INTERVAL,
        "atomic {atomic}: checkpoints {longest} bytes apart, over the threshold and a cycle's log"
    );
    let bound = 4 * INTERVAL + 2 * SEGMENT;
    assert!(
        retained <= bound,
        "atomic {atomic}: retained {retained} bytes: a sample sees the log from three checkpoints \
         before the named one, less a straddling batch, so at most four intervals of {INTERVAL} \
         and two segments, {bound}"
    );
    let values = session(&mut sim, atomic, |pager, _| {
        wrote
            .keys()
            .map(|&p| (p, value_of(pager, p)))
            .collect::<BTreeMap<_, _>>()
    });
    assert_eq!(wrote, values, "atomic {atomic}");
}

#[test]
fn a_long_session_keeps_its_log_from_the_checkpoint_three_before_the_named_one() {
    for atomic in [false, true] {
        long_session_keeps_its_log_bounded(atomic);
    }
}

#[test]
fn the_checkpointer_recycles_nothing_until_the_opens_readers_of_the_log_have_run() {
    let (mut sim, pages) = created(16, false);
    let (held, after, start) = session(&mut sim, false, |pager, rt| {
        let at_open = listed(rt, false);
        let first = Probe::of(pager).checkpoint();
        paced(pager, rt, &pages, 6 * EVERY);
        assert!(
            Probe::of(pager).checkpoint().get() >= first.get() + 4 * EVERY,
            "the checkpointer ran"
        );
        let held = listed(rt, false)[0] == at_open[0];
        storage::recycle_at_open(pager, None);
        let start = Probe::of(pager).appended().get();
        paced(pager, rt, &pages, 6 * EVERY);
        (held, listed(rt, false)[0], start)
    });
    assert!(
        held,
        "a segment was removed before the open's readers had run"
    );
    assert!(
        after >= start,
        "first segment {after:#x}, released at {start:#x}"
    );
}

#[test]
fn an_archive_behind_keeps_every_segment_it_has_not_archived_within_a_session() {
    let (mut sim, pages) = created(16, false);
    let (stalled, caught_up, through) = session(&mut sim, false, |pager, rt| {
        let through = Arc::new(AtomicU64::new(listed(rt, false)[0] + SEGMENT));
        let hook = Arc::clone(&through);
        pager.set_archive(Arc::new(move || {
            Some(Lsn::from_raw(hook.load(Ordering::SeqCst)))
        }));
        storage::recycle_at_open(pager, None);
        paced(pager, rt, &pages, 6 * EVERY);
        let stalled = listed(rt, false)[0];
        let end = Probe::of(pager).appended().get();
        through.store(segment_of(end), Ordering::SeqCst);
        paced(pager, rt, &pages, 6 * EVERY);
        (stalled, listed(rt, false)[0], (stalled, segment_of(end)))
    });
    let (archived, later) = through;
    assert_eq!(archived, stalled, "removed past what the archive holds");
    assert!(caught_up > archived && caught_up <= later, "{caught_up:#x}");
}

/// A pin that held the log through the checkpointer's cycles: once it drops, the checkpointer
/// recycles what the pin held with no more log forced.
#[test]
fn a_recycle_a_pin_stopped_runs_once_the_pin_drops() {
    let (mut sim, pages) = created(16, false);
    let (pinned, held, end, after) = session(&mut sim, false, |pager, rt| {
        storage::recycle_at_open(pager, None);
        let (pin, logged) = pager.pinned_checkpoint();
        paced(pager, rt, &pages, 6 * EVERY);
        let held = listed(rt, false)[0];
        let end = Probe::of(pager).appended().get();
        drop(pin);
        settle(rt);
        let after = (listed(rt, false)[0], Probe::of(pager).appended().get());
        (logged.at.get(), held, end, after)
    });
    let (first, appended) = after;
    assert!(
        held <= pinned,
        "the pin at {pinned:#x} held the log from {held:#x}"
    );
    assert!(
        appended - end < EVERY,
        "no threshold of log was forced after the pin dropped: {end:#x} to {appended:#x}"
    );
    assert!(
        first > pinned,
        "the log the pin held at {pinned:#x} is recycled once it drops: it starts at {first:#x}"
    );
}

#[test]
fn a_scrub_snapshot_taken_before_recycles_within_the_session_finds_nothing() {
    let (mut sim, pages) = created(16, false);
    let (found, first, snapshot_first) = session(&mut sim, false, |pager, rt| {
        storage::recycle_at_open(pager, None);
        let snapshot_first = listed(rt, false)[0];
        let log = pager.read_log(true);
        paced(pager, rt, &pages, 8 * EVERY);
        let found: Vec<Finding> = pages
            .iter()
            .flat_map(|&p| pager.check_page(p, &log).expect("every read succeeds"))
            .collect();
        (found, listed(rt, false)[0], snapshot_first)
    });
    assert!(
        first > snapshot_first,
        "nothing was recycled during the pass"
    );
    assert_eq!(Vec::<Finding>::new(), found);
}

fn lsn_of(files: &Files, pid: Pid) -> Lsn {
    storage::lsn(PAGER.page(files, pid))
}

fn refused_while_changed_frees_the_floor(atomic: bool) {
    let (mut sim, pages) = created(16, atomic);
    let pid = pages[0];
    let (logged, dirty, first) = session(&mut sim, atomic, |pager, rt| {
        storage::recycle_at_open(pager, None);
        put(pager, pid, 1);
        pager.checkpoint();
        put(pager, pid, 2);
        let page = pager.read(pid).unwrap();
        let logged = Lsn::from_raw(u64::from_le_bytes(page[..8].try_into().unwrap()));
        drop(page);
        pager.damage(pid, Damage::Checksum);
        paced(pager, rt, &pages[1..], 8 * EVERY);
        (
            logged,
            Probe::of(pager).dirty().contains_key(&pid),
            listed(rt, false)[0],
        )
    });
    assert!(!dirty, "atomic {atomic}: the refused page stayed dirty");
    assert!(
        first > logged.get(),
        "atomic {atomic}: first segment {first:#x}, change at {logged:?}"
    );
    assert_eq!(
        logged,
        lsn_of(&sim.files(), pid),
        "atomic {atomic}: the file holds the change"
    );
    let (value, findings) = session(&mut sim, atomic, |pager, _| {
        let findings = pager.verify().findings;
        (value_of(pager, pid), findings)
    });
    let damage = Damage::Checksum;
    assert_eq!(
        (2, vec![Finding::Page { pid, damage }]),
        (value, findings),
        "atomic {atomic}"
    );
}

#[test]
fn a_page_refused_while_changed_is_written_and_holds_no_segment_past_the_next_force() {
    for atomic in [false, true] {
        refused_while_changed_frees_the_floor(atomic);
    }
}

#[test]
fn a_database_quarantined_whole_recycles_nothing_within_the_session() {
    let (mut sim, pages) = created(16, false);
    let (before, after, cycled) = session(&mut sim, false, |pager, rt| {
        storage::recycle_at_open(pager, None);
        let before = listed(rt, false);
        pager
            .quarantine(Quarantine::Database, &ordered_for_test())
            .unwrap();
        let first = Probe::of(pager).checkpoint();
        paced(pager, rt, &pages, 6 * EVERY);
        let cycled = Probe::of(pager).checkpoint().get() >= first.get() + 4 * EVERY;
        (before, listed(rt, false), cycled)
    });
    assert!(cycled, "the checkpointer ran");
    assert_eq!(before[0], after[0]);
}

/// Returns the removals of `removals`, each a device event and a segment's base, in runs of one
/// recycle: removals at most two events apart, a removal and its directory force.
fn recycles(removals: &[(usize, u64)]) -> Vec<Vec<(usize, u64)>> {
    let mut runs: Vec<Vec<(usize, u64)>> = Vec::new();
    for &r in removals {
        match runs.last_mut() {
            Some(run) if r.0 <= run.last().unwrap().0 + 2 => run.push(r),
            _ => runs.push(vec![r]),
        }
    }
    runs
}

fn crash_through_recycles_in_session(atomic: bool) {
    let (sim, pages) = created(48, atomic);
    let files = sim.files();
    let acked: Arc<Mutex<Vec<(usize, Pid, u64)>>> = Arc::default();
    let removals: Arc<Mutex<Vec<(usize, u64)>>> = Arc::default();
    let wanted: BTreeSet<Pid> = pages.iter().copied().collect();
    let dir = format!("{}/", options(atomic).log_dir());
    let mut reached = [0; 2];
    each_crash_image(
        &files,
        5,
        24,
        1,
        Box::new(|rt| {
            let (pager, _) = Pager::open(rt.clone(), &options(atomic)).unwrap();
            storage::recycle_at_open(&pager, None);
            load(&pager, &pages, 2 * EVERY);
            let removes = rt.logged(Match::kind(OpKind::Remove).prefixed(&dir));
            rt.arm(Match::kinds([]));
            let mut log = Vec::new();
            let start = Probe::of(&pager).appended().get();
            for n in 0.. {
                if Probe::of(&pager).appended().get() >= start + 9 * EVERY {
                    break;
                }
                let pid = pages[n % pages.len()];
                put(&pager, pid, n as u64 + 1_000_000);
                log.push((rt.recorded(), pid, n as u64 + 1_000_000));
            }
            common::sleep(rt, Duration::from_secs(1));
            *acked.lock().unwrap() = log;
            *removals.lock().unwrap() = removes
                .entries()
                .iter()
                .map(|e| {
                    let name = &e.path().unwrap()[dir.len()..];
                    (e.recorded(), u64::from_str_radix(name, 16).unwrap())
                })
                .collect();
            let removed = removals.lock().unwrap();
            removed
                .iter()
                .flat_map(|&(e, _)| [e - 1, e, e + 1])
                .collect()
        }),
        &mut |at, image| {
            let held: BTreeSet<u64> = image
                .keys()
                .filter_map(|k| k.strip_prefix(&dir))
                .map(|n| u64::from_str_radix(n, 16).unwrap())
                .collect();
            let removed = recycles(&removals.lock().unwrap());
            for run in removed {
                let (first, last) = (run[0], run[run.len() - 1]);
                if (first.0 - 1..=first.0).contains(&at) && held.contains(&first.1) {
                    reached[0] += 1;
                }
                if run.len() >= 2
                    && (first.0..last.0).contains(&at)
                    && !held.contains(&first.1)
                    && held.contains(&last.1)
                {
                    reached[1] += 1;
                }
            }
            let acked = acked.lock().unwrap();
            let by: BTreeMap<Pid, u64> = acked
                .iter()
                .filter(|(e, _, _)| *e <= at)
                .map(|&(_, p, v)| (p, v))
                .collect();
            let last: BTreeMap<Pid, u64> = acked.iter().map(|&(_, p, v)| (p, v)).collect();
            let mut sim = Sim::with_files(4, Config::default(), image);
            let (findings, allocated, values) = session(&mut sim, atomic, |pager, _| {
                let values: BTreeMap<Pid, u64> =
                    by.keys().map(|&p| (p, value_of(pager, p))).collect();
                (pager.verify().findings, pager.allocated().unwrap(), values)
            });
            let allocated: BTreeSet<Pid> = allocated.into_iter().collect();
            assert_eq!(
                (Vec::<Finding>::new(), &wanted),
                (findings, &allocated),
                "atomic {atomic}: crash after event {at}"
            );
            for (pid, v) in values {
                assert!(
                    by[&pid] <= v && v <= last[&pid],
                    "atomic {atomic}: crash after event {at}: {pid:?} holds {v}, acknowledged {}",
                    by[&pid]
                );
            }
        },
    );
    assert!(
        reached.iter().all(|&n| n >= 1),
        "atomic {atomic}: crashes before a recycle's first removal and between two of its \
         removals: {reached:?}"
    );
}

#[test]
fn a_crash_between_a_recycles_checkpoint_and_its_removals_or_during_them_loses_nothing() {
    for atomic in [false, true] {
        crash_through_recycles_in_session(atomic);
    }
}

#[test]
fn a_list_page_the_device_cannot_read_moves_and_the_log_is_recycled_past_its_records() {
    let (mut sim, pages) = created(16, false);
    let (loaded, damaged) = pages.split_at(15);
    let damaged = damaged[0];
    let (old, new, at, (first, end)) = session(&mut sim, false, |pager, rt| {
        storage::recycle_at_open(pager, None);
        let old = pager.damage_list_page();
        pager.damage(old, Damage::Unreadable);
        let at = Probe::of(pager).appended().get();
        pager.damage(damaged, Damage::Checksum);
        assert_eq!(Some(old), pager.to_fold(), "the record is to fold");
        pager.checkpoint();
        let new = pager.damage_list_page();
        assert_eq!(None, pager.to_fold(), "the fold took the record");
        assert_eq!(
            Bitmapped::Free,
            pager.bitmapped(old),
            "the checkpoint frees the list page it replaced"
        );
        paced(pager, rt, loaded, 6 * EVERY);
        let kept = (listed(rt, false)[0], Probe::of(pager).appended().get());
        (old, new, at, kept)
    });
    assert_ne!(old, new, "the checkpoint moves the list");
    assert!(
        first > segment_of(at),
        "the log is recycled past the record's segment: first {first:#x}, record at {at:#x}"
    );
    let bound = 4 * INTERVAL + 2 * SEGMENT;
    assert!(
        end - first <= bound,
        "the log kept, {}, is within the checkpointer's four intervals and two segments, {bound}",
        end - first
    );
    let mut out = None;
    harness::finished(&mut sim, |rt| {
        let reads = Match::kind(OpKind::Read).offset(PAGER.range(old).start as u64);
        rt.plan(Plan::new().rule(reads, Action::Fail(IoError::Failed)));
        let (pager, _) = Pager::open(rt, &options(false)).unwrap();
        out = Some((
            pager.damage_list_page(),
            pager.unarmed(),
            Probe::of(&pager).records().pages().get(&damaged).copied(),
        ));
        pager.close();
    });
    assert_eq!(
        Some((new, None, Some(Damage::Checksum))),
        out,
        "the next open reads the record from the new list page, never reading the old one"
    );
}

#[test]
fn a_free_the_list_cannot_fold_clears_its_page_for_every_later_open() {
    let (mut sim, pages) = created(16, false);
    let freed = pages[15];
    let list = session(&mut sim, false, |pager, _| {
        let list = pager.damage_list_page();
        pager.damage(freed, Damage::Checksum);
        pager.checkpoint();
        pager.damage(list, Damage::Checksum);
        pager.free(freed).unwrap();
        assert_eq!(Some(list), pager.to_fold(), "the free is to fold");
        pager.checkpoint();
        assert_eq!(None, pager.to_fold(), "the fold is refused");
        list
    });
    harness::finished(&mut sim, |rt| {
        let reads = Match::kind(OpKind::Read).offset(PAGER.range(list).start as u64);
        rt.plan(Plan::new().rule(reads, Action::Fail(IoError::Failed)));
        let (pager, _) = Pager::open(rt, &options(false)).unwrap();
        let unread = PageError {
            pid: list,
            damage: Damage::Unreadable,
        };
        assert_eq!(
            (BTreeSet::new(), Some(Unarmed::Page(unread))),
            (Probe::of(&pager).marks(), pager.unarmed()),
            "the open cannot read the list: it marks nothing and is unarmed by the list"
        );
        let replayed = Probe::of(&pager).records().pages().get(&freed).copied();
        assert_eq!(None, replayed, "the open replays the free");
        pager.checkpoint();
        pager.close();
    });
    let recorded = session(&mut sim, false, |pager, _| {
        Probe::of(pager).records().pages().get(&freed).copied()
    });
    assert_eq!(None, recorded, "the open after");
}

/// Pages recorded damaged whose copies on the device are sound, so that only the list says a read
/// must not serve them: one the list alone names, and one it names that a later free ended.
#[test]
fn a_checked_read_refuses_what_only_a_list_the_open_could_not_read_names() {
    let (mut sim, pages) = created(16, false);
    let (named, freed) = (pages[14], pages[15]);
    let list = session(&mut sim, false, |pager, _| {
        let list = pager.damage_list_page();
        pager.damage(named, Damage::Checksum);
        pager.damage(freed, Damage::Checksum);
        pager.checkpoint();
        pager.damage(list, Damage::Checksum);
        pager.free(freed).unwrap();
        pager.checkpoint();
        list
    });
    harness::finished(&mut sim, |rt| {
        let reads = Match::kind(OpKind::Read).offset(PAGER.range(list).start as u64);
        rt.plan(Plan::new().rule(reads, Action::Fail(IoError::Failed)));
        let (pager, _) = Pager::open(rt.clone(), &options(false)).unwrap();
        let unread = Unarmed::Page(PageError {
            pid: list,
            damage: Damage::Unreadable,
        });
        assert_eq!(Err(Uncheckable::Unread(unread)), pager.check_reads());
        assert_eq!(None, pager.read(named).err(), "no check stands");
        rt.plan(Plan::new());
        assert_eq!(Ok(()), pager.check_reads());
        let refused: Vec<(Pid, Damage)> = pages
            .iter()
            .filter_map(|&p| pager.read(p).err().map(|e| (e.pid, e.damage)))
            .collect();
        assert_eq!(vec![(named, Damage::Checksum)], refused);
        pager.close();
    });
}

#[test]
fn verify_and_scrub_pass_a_page_whose_record_this_open_was_recycled_within_it() {
    let (mut sim, pages) = created(16, false);
    let (written, first, verified, scrubbed, damaged) = session(&mut sim, false, |pager, rt| {
        storage::recycle_at_open(pager, None);
        put(pager, pages[0], 1);
        let written = Probe::of(pager).appended().get();
        paced(pager, rt, &pages[1..], 8 * EVERY);
        let first = listed(rt, false)[0];
        let verified = pager.verify().findings;
        let log = pager.read_log(true);
        let scrubbed: Vec<Finding> = pages
            .iter()
            .flat_map(|&p| pager.check_page(p, &log).expect("every read succeeds"))
            .collect();
        (written, first, verified, scrubbed, pager.damaged())
    });
    assert!(
        first > written,
        "the record at {written:#x} was not recycled, first segment {first:#x}"
    );
    assert_eq!(Vec::<Finding>::new(), verified);
    assert_eq!(Vec::<Finding>::new(), scrubbed);
    assert_eq!(BTreeMap::new(), damaged);
}

/// The allocated pages at each boundary a step hook met.
type Seen = Arc<Mutex<Vec<(Step, Vec<Pid>)>>>;

#[test]
fn a_list_move_keeps_both_list_pages_out_of_the_allocated_pages_until_the_old_one_is_freed() {
    let (mut sim, pages) = created(16, false);
    let (old, new, seen, after) = session(&mut sim, false, |pager, _| {
        let old = pager.damage_list_page();
        pager.damage(old, Damage::Unreadable);
        pager.damage(pages[0], Damage::Checksum);
        let seen: Seen = Arc::default();
        let (weak, at) = (pager.downgrade(), seen.clone());
        pager.steps().set(Arc::new(move |step| {
            if let Some(pager) = Pager::upgrade(&weak) {
                at.lock().unwrap().push((step, pager.allocated().unwrap()));
            }
        }));
        pager.checkpoint();
        pager.steps().set(Arc::new(|_| {}));
        let seen = std::mem::take(&mut *seen.lock().unwrap());
        (
            old,
            pager.damage_list_page(),
            seen,
            pager.allocated().unwrap(),
        )
    });
    assert_ne!(old, new, "the checkpoint moves the list");
    let steps: Vec<Step> = seen.iter().map(|(s, _)| *s).collect();
    let checkpoint = [Checkpoint::Folded, Checkpoint::Forced].map(Step::Checkpoint);
    assert_eq!(checkpoint.to_vec(), steps, "the checkpoint's boundaries");
    let wanted: Vec<Pid> = pages.clone();
    for (step, allocated) in seen {
        assert_eq!(
            wanted, allocated,
            "at {step:?}, the old list page {old:?} and new {new:?}"
        );
    }
    assert_eq!(wanted, after, "once the old list page is freed");
}

#[test]
fn a_crash_at_any_step_of_a_list_move_keeps_the_record_and_leaks_at_most_one_list_page() {
    let (sim, pages) = created(16, false);
    let files = sim.files();
    let damaged = pages[15];
    let moved: Arc<Mutex<(Pid, Pid)>> = Arc::default();
    let wanted: BTreeSet<Pid> = pages.iter().copied().collect();
    let mut reached = [0; 3];
    each_crash_image(
        &files,
        6,
        24,
        1,
        Box::new(|rt| {
            let (pager, _) = Pager::open(rt.clone(), &options(false)).unwrap();
            let old = pager.damage_list_page();
            pager.damage(old, Damage::Unreadable);
            pager.damage(damaged, Damage::Checksum);
            rt.arm(Match::kinds([]));
            let start = rt.recorded();
            pager.checkpoint();
            let end = rt.recorded();
            *moved.lock().unwrap() = (old, pager.damage_list_page());
            pager.close();
            (start..=end + 1).collect()
        }),
        &mut |at, image| {
            let (old, new) = *moved.lock().unwrap();
            let mut sim = Sim::with_files(6, Config::default(), image);
            let (named, record, allocated) = session(&mut sim, false, |pager, _| {
                let record = Probe::of(pager).records().pages().get(&damaged).copied();
                (pager.damage_list_page(), record, pager.allocated().unwrap())
            });
            let leaked: BTreeSet<Pid> = allocated
                .into_iter()
                .filter(|p| !wanted.contains(p))
                .collect();
            assert_eq!(Some(Damage::Checksum), record, "crash after event {at}");
            let other = if named == old { new } else { old };
            assert!(
                [old, new].contains(&named) && leaked.iter().all(|&p| p == other),
                "crash after event {at}: names {named:?} of {old:?} and {new:?}, leaks {leaked:?}"
            );
            let step = match (named == new, leaked.is_empty()) {
                (false, _) => 0,
                (true, false) => 1,
                (true, true) => 2,
            };
            reached[step] += 1;
        },
    );
    assert!(
        reached.iter().all(|&n| n >= 1),
        "crashes before the header names the new page, before the old one's free, and after it: \
         {reached:?}"
    );
}

/// The threshold of log forced that makes a checkpoint due under [`verifies_beside_writes`].
const VERIFIED_EVERY: u64 = 16 * 1024;

/// Returns the options of [`verifies_beside_writes`]: 8 KiB segments, a checkpoint due every
/// [`VERIFIED_EVERY`].
fn verified_options() -> Options {
    Options {
        segment_size: 8 * 1024,
        checkpoint_every: VERIFIED_EVERY,
        ..options(false)
    }
}

/// What runs of `verify_live` beside writers found: the runs, those a checkpoint landed during,
/// the findings, whether the checkpointer recycled and the most segments the log held after a run.
struct Verified {
    runs: usize,
    overlapped: usize,
    found: Vec<Finding>,
    recycled: bool,
    most: usize,
}

/// Run two writers forcing `thresholds` times 16 KiB of page writes, checkpoints due every 16 KiB
/// over 8 KiB segments, while the checkpointer recycles within the session and the calling thread
/// runs `verify_live` until they end, sleeping `pause` between runs when given.
fn verifies_beside_writes(
    seed: u64,
    (files, pages): &(Files, Vec<Pid>),
    pause: Option<Duration>,
    thresholds: u64,
) -> Verified {
    const EVERY: u64 = VERIFIED_EVERY;
    let options = verified_options();
    let mut sim = Sim::with_files(seed, Config::default(), files.clone());
    let mut out = None;
    harness::finished(&mut sim, |rt| {
        let (pager, _) = Pager::open(rt.clone(), &options).unwrap();
        storage::recycle_at_open(&pager, None);
        let writing = Arc::new(AtomicU64::new(2));
        let writers: Vec<_> = pages
            .chunks(pages.len() / 2)
            .map(|half| {
                let (pager, rt2, half, writing) =
                    (pager.clone(), rt.clone(), half.to_vec(), writing.clone());
                rt.spawn("writer", move || {
                    let start = Probe::of(&pager).appended().get();
                    while Probe::of(&pager).appended().get() < start + thresholds * EVERY {
                        load(&pager, &half, EVERY / 4);
                        common::sleep(&rt2, Duration::from_millis(1));
                    }
                    writing.fetch_sub(1, Ordering::Relaxed);
                })
            })
            .collect();
        let oldest = listed(&rt, false)[0];
        let mut v = Verified {
            runs: 0,
            overlapped: 0,
            found: Vec::new(),
            recycled: false,
            most: 0,
        };
        while writing.load(Ordering::Relaxed) > 0 {
            let before = Probe::of(&pager).checkpoint();
            v.found.extend(pager.verify_live().findings);
            v.overlapped += usize::from(Probe::of(&pager).checkpoint() > before);
            v.runs += 1;
            v.most = v.most.max(listed(&rt, false).len());
            if let Some(pause) = pause {
                common::sleep(&rt, pause);
            }
        }
        for w in writers {
            rt.join(w);
        }
        v.recycled = listed(&rt, false)[0] > oldest;
        pager.close();
        out = Some(v);
    });
    out.expect("the run ended")
}

/// Returns the closed file of 16 data pages the runs of [`verifies_beside_writes`] open, and
/// the pages.
fn sixteen_pages() -> (Files, Vec<Pid>) {
    let mut sim = Sim::new(3, Config::default());
    let mut pages = Vec::new();
    harness::finished(&mut sim, |rt| {
        let pager = Pager::create(rt, &verified_options()).unwrap();
        pages = (0..16)
            .map(|_| pager.allocate(1, PageKind::HeapSlotted, 7).unwrap())
            .collect();
        pager.close();
    });
    (sim.files(), pages)
}

/// Space: seeds 1 to 3, eight times as many under `deep`, each running
/// [`verifies_beside_writes`] with a millisecond between runs. No run finds anything, a checkpoint
/// lands during at least three runs and the checkpointer recycles.
#[test]
fn verify_beside_writes_checkpoints_and_recycles_finds_nothing() {
    let files = sixteen_pages();
    for seed in profile::sweep(1..4) {
        let v = verifies_beside_writes(seed, &files, Some(Duration::from_millis(1)), 9);
        assert_eq!(Vec::<Finding>::new(), v.found, "seed {seed}");
        assert!(v.recycled, "seed {seed}: the checkpointer recycled nothing");
        let what = format!("seed {seed}: runs of {} a checkpoint landed during", v.runs);
        profile::assert_reached(&what, v.overlapped, 3);
    }
}

/// Space: seed 1, eight seeds under `deep`, each running [`verifies_beside_writes`] with a
/// millisecond between runs over 9 thresholds of log and over 18, so a new run pins the log while
/// the recycle its last run stopped is under way. The checkpointer recycles, and the most segments
/// the log holds after a run over 18 thresholds is at most one more than over 9.
#[test]
fn back_to_back_verifies_keep_the_log_within_a_bound() {
    let files = sixteen_pages();
    for seed in profile::sweep(1..2) {
        let pause = Some(Duration::from_millis(1));
        let n = verifies_beside_writes(seed, &files, pause, 9);
        let twice = verifies_beside_writes(seed, &files, pause, 18);
        for v in [&n, &twice] {
            assert_eq!(Vec::<Finding>::new(), v.found, "seed {seed}");
            assert!(v.recycled, "seed {seed}: the checkpointer recycled nothing");
        }
        assert!(
            twice.most <= n.most + 1,
            "seed {seed}: the log held up to {} segments over 9 thresholds, {} over 18",
            n.most,
            twice.most
        );
    }
}

/// Space: each of the first six writes of each header copy after an open that records damage of
/// a page and of its damage list page, crashed before its force with only its first atomic unit
/// landed or all but it, as checkpoints run between forced writes of seven other pages. Each
/// reopen finds the damage recorded alone and holds each page's value at or past the last one
/// acknowledged, and a crash that leaves the copy failing its check, the checkpoint moving the
/// damage list having changed another unit of it, is reached.
#[test]
fn a_crash_tearing_a_header_write_loses_nothing_and_passes_over_a_copy_failing_its_check() {
    use crate::storage::header::FileHeader;
    let (created, mut pages) = created(8, false);
    let damaged = pages.pop().expect("eight pages");
    let units = harness::PAGE / Config::default().faults.geometry.sector() as usize;
    let lone = |first: bool| (0..units).map(|u| (u == 0) == first).collect::<Vec<bool>>();
    let (mut cases, mut torn) = (0, 0);
    for (copy, n, first) in
        (0..2).flat_map(|c| (0..6).flat_map(move |n| [(c, n, true), (c, n, false)]))
    {
        let case = format!("copy {copy}, write {n}, first unit alone {first}");
        let mut sim = Sim::with_files(9, Config::default(), created.files());
        let acked: Arc<Mutex<BTreeMap<Pid, u64>>> = Arc::default();
        let outcome = sim.run(|rt| {
            let (pager, _) = Pager::open(rt.clone(), &options(false)).unwrap();
            pager.damage(pager.damage_list_page(), Damage::Unreadable);
            pager.damage(damaged, Damage::Checksum);
            let header = Match::kind(OpKind::Write)
                .path(harness::NAME)
                .offset(copy * harness::PAGE as u64);
            rt.arm(header);
            let rt2 = rt.clone();
            let crash = move || {
                let syncs = Match::kind(OpKind::Sync).path(harness::NAME);
                rt2.extend(Plan::new().rule(syncs, Action::Hold).lasting());
                rt2.crash_after(Duration::from_millis(1));
            };
            rt.plan(Plan::new().at(n, Action::Tear(lone(first), Box::new(crash))));
            for n in 0..64 * 64 {
                let (pid, value) = (pages[n % pages.len()], n as u64 + 1);
                put(&pager, pid, value);
                acked.lock().unwrap().insert(pid, value);
                if n % 64 == 63 {
                    pager.checkpoint();
                }
            }
        });
        assert_eq!(adtb_sim::Outcome::Crashed, outcome, "{case}");
        cases += 1;
        let image = sim.files();
        let at = copy as usize * harness::PAGE;
        let copied = &image[harness::NAME][at..at + harness::PAGE];
        torn += usize::from(FileHeader::decode(copy, copied).is_none());
        let acked = acked.lock().unwrap().clone();
        let mut sim = Sim::with_files(9, Config::default(), image);
        let (findings, values) = session(&mut sim, false, |pager, _| {
            let values: BTreeMap<Pid, u64> =
                acked.keys().map(|&p| (p, value_of(pager, p))).collect();
            (pager.verify().findings, values)
        });
        let found = vec![Finding::Page {
            pid: damaged,
            damage: Damage::Checksum,
        }];
        assert_eq!(found, findings, "{case}");
        for (pid, v) in values {
            assert!(
                v >= acked[&pid],
                "{case}: {pid:?} holds {v}, acknowledged {}",
                acked[&pid]
            );
        }
    }
    profile::assert_reached("a crash tearing a header write", cases, 24);
    profile::assert_reached(
        "a crash leaving a header copy that fails its check",
        torn,
        1,
    );
}
