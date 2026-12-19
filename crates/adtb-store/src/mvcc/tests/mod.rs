use std::collections::{BTreeMap, BTreeSet};
use std::convert::Infallible;

use std::ops::Bound;
use std::sync::Arc;
use std::time::SystemTime;

use super::StopsEarly;
use super::clog::{locate, per_page, set_status, status_at};
use super::txn::{Assign, assign, extend};
use super::{
    Access, Conflict, Holds, Limits, Probe, RESERVATION, Reader, Safety, Scope, SerialId,
    Serializer, Snapshot, Status, Write, Writers, Xid,
};
use crate::key::{CtorId, Tid};
use crate::storage::{HEADER_LEN, Pid};
use crate::testing::writers;

mod clog;

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
}

#[test]
fn status_bits_round_trip_without_disturbing_neighbours() {
    let mut page = vec![0; 4096];
    let n = per_page(page.len()) as usize;
    assert_eq!((4096 - HEADER_LEN - 8) * 4, n);
    for i in (0..n).step_by(3) {
        set_status(&mut page, i, Status::Committed);
    }
    for i in (1..n).step_by(3) {
        set_status(&mut page, i, Status::Aborted);
    }
    for i in 0..n {
        let want = match i % 3 {
            0 => Status::Committed,
            1 => Status::Aborted,
            _ => Status::InProgress,
        };
        assert_eq!(Ok(want), status_at(&page, i), "index {i}");
    }
    assert_eq!(
        [0; HEADER_LEN + 8],
        page[..HEADER_LEN + 8],
        "the header and page number"
    );
}

#[test]
fn ids_never_wrap() {
    let per = per_page(65536);
    let top = Xid::from_raw(u64::MAX - 1);
    let (n, i) = locate(top, per);
    assert_eq!(top.get(), n * per + i as u64);
    assert_eq!(
        Some(Xid::from_raw(1 + RESERVATION)),
        extend(Xid::from_raw(1))
    );
    assert_eq!(
        Some(Xid::from_raw(u64::MAX)),
        extend(Xid::from_raw(u64::MAX - 3))
    );
    assert_eq!(None, extend(Xid::from_raw(u64::MAX)));

    let old = Xid::from_raw(1);
    let s = Snapshot::new(top, Xid::from_raw(u64::MAX), vec![top]);
    let committed = |_| Ok::<_, Infallible>(Status::Committed);
    let r = Reader::over(committed, s, None);
    assert_eq!(Ok(true), r.counts_committed(old));
    assert_eq!(Ok(false), r.counts_committed(top));
    let visible = |xmax| r.sees(&writers(old.get(), xmax)).map(|s| s.visible());
    assert_eq!(Ok(true), visible(0));
    assert_eq!(Ok(false), visible(u64::MAX - 2));
}

#[test]
fn the_in_progress_test_precedes_the_lookup() {
    let s = Snapshot::new(
        Xid::from_raw(10),
        Xid::from_raw(20),
        vec![10, 14].into_iter().map(Xid::from_raw).collect(),
    );
    let unreachable = |x: Xid| -> Result<Status, Infallible> { panic!("looked up {x:?}") };
    let r = Reader::over(unreachable, s, Some(Xid::from_raw(14)));
    for x in [10, 14, 20, 21, 1000] {
        assert_eq!(Ok(false), r.counts_committed(Xid::from_raw(x)));
    }
    let visible = |xmin, xmax| r.sees(&writers(xmin, xmax)).map(|s| s.visible());
    assert_eq!(Ok(true), visible(14, 0));
    assert_eq!(Ok(false), visible(14, 14));
    assert_eq!(Ok(false), visible(10, 0));
    assert_eq!(Ok(false), visible(20, 0));
}

#[test]
fn a_version_precedes_only_a_successor_its_deleter_inserted() {
    assert!(writers(3, 7).precedes(&writers(7, 0)));
    assert!(writers(3, 7).precedes(&writers(7, 9)));
    assert!(!writers(3, 7).precedes(&writers(8, 0)));
    assert!(!writers(3, 7).precedes(&writers(3, 7)));
    let unwritten = Writers::decode(&[0; Writers::LEN]);
    assert!(!writers(3, 0).precedes(&unwritten));
    assert!(!writers(3, 0).precedes(&writers(3, 0)));
}

#[test]
#[expect(clippy::cognitive_complexity, reason = "split it below the threshold")]
fn visibility_matches_a_model_of_random_histories() {
    let mut rng = Rng(0x2545_f491_4f6c_dd1d);
    let (mut on_inserter, mut on_deleter) = (0, 0);
    for round in 0..200 {
        let mut ends: BTreeMap<Xid, Option<(usize, Status)>> = BTreeMap::new();
        let mut running: BTreeSet<Xid> = BTreeSet::new();
        let mut next = Xid::FIRST;
        let mut snapshots: Vec<(usize, Option<Xid>, Snapshot)> = Vec::new();
        let mut versions: Vec<(u64, u64)> = Vec::new();
        for event in 0..300 {
            match rng.below(10) {
                0..=2 => {
                    running.insert(next);
                    ends.insert(next, None);
                    next = Xid::from_raw(next.get() + 1);
                }
                3..=5 if !running.is_empty() => {
                    let pick = rng.below(running.len() as u64) as usize;
                    let x = *running.iter().nth(pick).unwrap();
                    running.remove(&x);
                    let status = if rng.below(3) == 0 {
                        Status::Aborted
                    } else {
                        Status::Committed
                    };
                    ends.insert(x, Some((event, status)));
                }
                6 | 7 if !running.is_empty() => {
                    let pick = rng.below(running.len() as u64) as usize;
                    let writer = *running.iter().nth(pick).unwrap();
                    if versions.is_empty() || rng.below(2) == 0 {
                        versions.push((writer.get(), 0));
                    } else {
                        let v = rng.below(versions.len() as u64) as usize;
                        if versions[v].1 == 0 {
                            versions[v].1 = writer.get();
                        }
                    }
                }
                _ => {
                    let in_progress: Vec<Xid> = running.iter().copied().collect();
                    let xmin = in_progress.first().copied().unwrap_or(next);
                    let reader = (!in_progress.is_empty() && rng.below(2) == 0)
                        .then(|| in_progress[rng.below(in_progress.len() as u64) as usize]);
                    snapshots.push((event, reader, Snapshot::new(xmin, next, in_progress)));
                }
            }
        }
        let status = |x: Xid| -> Result<Status, Infallible> {
            Ok(ends[&x].map_or(Status::InProgress, |(_, s)| s))
        };
        for (taken, reader, s) in snapshots {
            let committed_then = |x: u64| {
                Some(Xid::from_raw(x)) == reader
                    || ends
                        .get(&Xid::from_raw(x))
                        .copied()
                        .flatten()
                        .is_some_and(|(at, st)| at < taken && st == Status::Committed)
            };
            let concurrent = |x: u64| {
                (!committed_then(x)
                    && ends[&Xid::from_raw(x)].is_none_or(|(_, st)| st != Status::Aborted))
                .then_some(Xid::from_raw(x))
            };
            let r = Reader::over(status, s, reader);
            for &(xmin, xmax) in &versions {
                let visible = committed_then(xmin) && (xmax == 0 || !committed_then(xmax));
                let before = match xmax {
                    _ if !committed_then(xmin) => concurrent(xmin),
                    0 => None,
                    _ => concurrent(xmax),
                };
                if before.is_some() {
                    if committed_then(xmin) {
                        on_deleter += 1;
                    } else {
                        on_inserter += 1;
                    }
                }
                let seen = r.sees(&writers(xmin, xmax)).unwrap();
                assert_eq!(
                    (visible, before),
                    (seen.visible(), r.before(seen).unwrap()),
                    "round {round}: version ({xmin}, {xmax}) at {r:?}"
                );
            }
        }
    }
    assert!(
        on_inserter > 0 && on_deleter > 0,
        "the histories read {on_inserter} versions before their inserter and {on_deleter} before \
         their deleter"
    );
}

#[test]
fn the_watermark_never_passes_a_live_snapshot() {
    let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
    let mut holds = Holds::default();
    let mut live: Vec<(super::SnapshotId, Xid, Scope)> = Vec::new();
    let mut replicas: BTreeMap<u64, BTreeMap<u32, Xid>> = BTreeMap::new();
    let mut next = 1;
    for _ in 0..5000 {
        next += rng.below(3);
        match rng.below(8) {
            0..=2 => {
                let xmin = Xid::from_raw(next - rng.below(next.min(20)));
                let scope = if rng.below(4) == 0 {
                    Scope::Every
                } else {
                    Scope::Heaps((0..rng.below(3)).map(|_| rng.below(6) as u32).collect())
                };
                live.push((
                    holds.hold(xmin, scope.clone(), SystemTime::UNIX_EPOCH, Arc::default()),
                    xmin,
                    scope,
                ));
            }
            3 | 4 if !live.is_empty() => {
                let (id, _, _) = live.swap_remove(rng.below(live.len() as u64) as usize);
                holds.release(id);
            }
            5 => {
                let replica = rng.below(3);
                let report: BTreeMap<u32, Xid> = (0..rng.below(3))
                    .map(|_| {
                        (
                            rng.below(6) as u32,
                            Xid::from_raw(next - rng.below(next.min(30))),
                        )
                    })
                    .collect();
                holds.report_replica(replica, report.clone());
                replicas.insert(replica, report);
            }
            6 => {
                let replica = rng.below(3);
                holds.forget_replica(replica);
                replicas.remove(&replica);
            }
            _ => {}
        }
        for heap in 0..6 {
            let w = holds.watermark(heap, Xid::from_raw(next));
            let covering = live
                .iter()
                .filter(|(_, _, scope)| match scope {
                    Scope::Every => true,
                    Scope::Heaps(hs) => hs.contains(&heap),
                })
                .map(|(_, xmin, _)| *xmin);
            let reported = replicas.values().filter_map(|r| r.get(&heap).copied());
            let oldest = covering.chain(reported).fold(Xid::from_raw(next), Xid::min);
            assert_eq!(oldest, w, "heap {heap}");
        }
    }
}

#[test]
fn a_scoped_reader_holds_back_only_its_heaps() {
    let mut holds = Holds::default();
    let report = holds.hold(
        Xid::from_raw(5),
        Scope::Heaps(BTreeSet::from([1])),
        SystemTime::UNIX_EPOCH,
        Arc::default(),
    );
    assert_eq!(Xid::from_raw(5), holds.watermark(1, Xid::from_raw(50)));
    assert_eq!(Xid::from_raw(50), holds.watermark(2, Xid::from_raw(50)));
    let interactive = holds.hold(
        Xid::from_raw(9),
        Scope::Every,
        SystemTime::UNIX_EPOCH,
        Arc::default(),
    );
    assert_eq!(Xid::from_raw(9), holds.watermark(2, Xid::from_raw(50)));
    holds.release(report);
    assert_eq!(Xid::from_raw(9), holds.watermark(1, Xid::from_raw(50)));
    holds.release(interactive);
    assert_eq!(Xid::from_raw(50), holds.watermark(1, Xid::from_raw(50)));
}

fn statuses(table: &[(u64, Status)]) -> impl Fn(Xid) -> Result<Status, Infallible> + '_ {
    |x| {
        Ok(table
            .iter()
            .find(|(id, _)| *id == x.get())
            .map_or(Status::Committed, |(_, s)| *s))
    }
}

/// Transaction 10 probing at a snapshot that counts 1 to 4 as committed, with 5 to 9 started
/// later or running: 5 and 6 still running, 7 committed after the snapshot, 8 aborted.
fn probe(xmin: u64, xmax: u64) -> Probe {
    let snapshot = Snapshot::new(
        Xid::from_raw(5),
        Xid::from_raw(7),
        vec![Xid::from_raw(5), Xid::from_raw(6)],
    );
    let table = [
        (5, Status::InProgress),
        (6, Status::InProgress),
        (7, Status::Committed),
        (8, Status::Aborted),
        (10, Status::InProgress),
    ];
    Reader::over(statuses(&table), snapshot, Some(Xid::from_raw(10)))
        .probe_unique(Xid::from_raw(10), &writers(xmin, xmax), false, HEAP)
        .unwrap()
}

#[test]
fn a_unique_probe_answers_each_status_of_the_inserter_and_deleter() {
    let cases = [
        ((3, 0), Probe::Conflict),
        ((7, 0), Probe::Fail(later(7))),
        ((5, 0), Probe::Wait(Xid::from_raw(5))),
        ((5, 5), Probe::Wait(Xid::from_raw(5))),
        ((2, 3), Probe::Skip),
        ((2, 7), Probe::Fail(later(7))),
        ((2, 6), Probe::Wait(Xid::from_raw(6))),
        ((7, 6), Probe::Fail(later(7))),
        ((8, 0), Probe::Skip),
        ((2, 10), Probe::Skip),
        ((10, 10), Probe::Skip),
        ((2, 8), Probe::Conflict),
        ((7, 8), Probe::Fail(later(7))),
        ((10, 0), Probe::Conflict),
    ];
    for ((xmin, xmax), want) in cases {
        assert_eq!(want, probe(xmin, xmax), "inserter {xmin}, deleter {xmax}");
    }
}

#[test]
fn a_write_waits_for_a_running_deleter_and_fails_on_a_committed_one() {
    let table = [
        (5, Status::InProgress),
        (7, Status::Committed),
        (8, Status::Aborted),
    ];
    let snapshot = Snapshot::new(Xid::from_raw(5), Xid::from_raw(9), vec![Xid::from_raw(5)]);
    let r = Reader::over(statuses(&table), snapshot, Some(Xid::from_raw(10)));
    let check = |xmax| {
        r.check_write(Xid::from_raw(10), &writers(1, xmax), HEAP)
            .unwrap()
    };
    assert_eq!(Write::Proceed, check(0));
    assert_eq!(Write::Proceed, check(10));
    assert_eq!(Write::Proceed, check(8));
    assert_eq!(Write::Wait(Xid::from_raw(5)), check(5));
    assert_eq!(Write::Fail(later(7)), check(7));
}

#[test]
fn a_read_depends_on_concurrent_writers_only() {
    let snapshot = Snapshot::new(
        Xid::from_raw(5),
        Xid::from_raw(7),
        vec![Xid::from_raw(5), Xid::from_raw(6)],
    );
    let table = [
        (5, Status::InProgress),
        (6, Status::InProgress),
        (7, Status::Committed),
        (8, Status::Aborted),
    ];
    let r = Reader::over(statuses(&table), snapshot, Some(Xid::from_raw(10)));
    let before = |xmin, xmax| r.before(r.sees(&writers(xmin, xmax)).unwrap()).unwrap();
    assert_eq!(Some(Xid::from_raw(5)), before(5, 0));
    assert_eq!(Some(Xid::from_raw(7)), before(7, 0));
    assert_eq!(Some(Xid::from_raw(6)), before(2, 6));
    assert_eq!(Some(Xid::from_raw(7)), before(2, 7));
    assert_eq!(None, before(2, 3));
    assert_eq!(None, before(2, 0));
    assert_eq!(None, before(8, 0));
    assert_eq!(None, before(2, 8));
    assert_eq!(None, before(10, 0));
    assert_eq!(None, before(2, 10));
}

const HEAP: u32 = 10;
const INDEX: Pid = Pid::from_raw(100);
const G: CtorId = CtorId::from_raw(1);
const E: CtorId = CtorId::from_raw(3);

fn key(k: u8) -> Vec<u8> {
    vec![k]
}

fn read_key(s: &mut Serializer, id: SerialId, k: u8, ctors: &[CtorId]) {
    s.read_range(
        id,
        INDEX,
        Bound::Included(key(k)),
        Bound::Included(key(k)),
        ctors.iter().copied().collect(),
    )
    .unwrap();
}

fn rw(s: &mut Serializer, x: u64) -> SerialId {
    s.begin(Access::ReadWrite(Xid::from_raw(x)))
}

fn later(x: u64) -> Conflict {
    super::conflict::later(Xid::from_raw(x), HEAP)
}

fn dangerous(with: &[u64], heap: u32) -> Conflict {
    super::conflict::dangerous(with.iter().map(|&x| Xid::from_raw(x)).collect(), heap)
}

fn commit(s: &mut Serializer, id: SerialId) -> Result<(), Conflict> {
    s.precommit(id)?;
    s.committed(id);
    Ok(())
}

fn tid(page: u64, slot: u16) -> Tid {
    Tid::new(page, slot).unwrap()
}

#[test]
fn a_writer_that_aborts_leaves_the_snapshot_safe() {
    let mut s = Serializer::default();
    let t1 = rw(&mut s, 1);
    let d = s.begin(Access::Deferrable);
    assert_eq!(vec![d], s.aborted(t1));
    assert_eq!(Safety::Safe, s.safety(d));
}

#[test]
fn an_open_scan_conflicts_with_any_insert_into_its_heap() {
    let mut s = Serializer::default();
    let (r, w) = (rw(&mut s, 1), rw(&mut s, 2));
    s.read_scan(r, HEAP).unwrap().expect("a scan lock");
    s.insert_heap(w, HEAP + 1).unwrap();
    assert!(s.writers_after(r).is_empty());
    s.insert_heap(w, HEAP).unwrap();
    assert_eq!(BTreeSet::from([w]), s.writers_after(r));
}

#[test]
fn an_open_scan_leaves_tuple_reads_their_own_locks() {
    let mut s = Serializer::default();
    let (r, w) = (rw(&mut s, 1), rw(&mut s, 2));
    let scan = s.read_scan(r, HEAP).unwrap().expect("a scan lock");
    s.read_tuple(r, HEAP, tid(9, 1)).unwrap();
    s.end_scan(r, HEAP, scan, Some((&StopsEarly::tested(), &[5])));
    s.write_at(w, HEAP, tid(9, 1)).unwrap();
    assert_eq!(BTreeSet::from([w]), s.writers_after(r));
}

#[test]
fn a_writer_that_began_after_the_reader_committed_does_not_conflict() {
    let mut s = Serializer::default();
    let (r, keep) = (rw(&mut s, 1), rw(&mut s, 2));
    read_key(&mut s, r, 1, &[E]);
    commit(&mut s, r).unwrap();
    let w = rw(&mut s, 3);
    s.insert_entry(w, INDEX, (&key(1), E), HEAP).unwrap();
    assert!(s.readers_before(w).is_empty());
    s.insert_entry(keep, INDEX, (&key(1), E), HEAP).unwrap();
    assert_eq!(BTreeSet::from([r]), s.readers_before(keep));
}

#[test]
fn committed_transactions_are_forgotten_once_no_concurrent_one_runs() {
    let mut s = Serializer::default();
    let (t1, t2) = (rw(&mut s, 1), rw(&mut s, 2));
    read_key(&mut s, t1, 1, &[E]);
    commit(&mut s, t1).unwrap();
    assert_eq!(2, s.tracked());
    commit(&mut s, t2).unwrap();
    assert_eq!(0, s.tracked());
}

#[test]
fn a_failure_names_the_other_transactions_of_its_conflict() {
    let mut s = Serializer::default();
    let (t1, t2, t3) = (rw(&mut s, 1), rw(&mut s, 2), rw(&mut s, 3));
    read_key(&mut s, t1, 1, &[E]);
    s.insert_entry(t2, INDEX, (&key(1), E), HEAP).unwrap();
    read_key(&mut s, t2, 2, &[E]);
    s.insert_entry(t3, INDEX, (&key(2), E), HEAP + 1).unwrap();
    commit(&mut s, t3).unwrap();
    assert_eq!(Err(dangerous(&[1, 3], HEAP + 1)), commit(&mut s, t2));
}

#[test]
fn a_deferrable_transaction_waits_out_writers_and_takes_no_locks() {
    let mut s = Serializer::default();
    let t1 = rw(&mut s, 1);
    let d = s.begin(Access::Deferrable);
    assert_eq!(Safety::Pending(Xid::from_raw(1)), s.safety(d));
    read_key(&mut s, t1, 1, &[E]);
    assert_eq!(vec![d], s.committed(t1));
    assert_eq!(Safety::Safe, s.safety(d));
    read_key(&mut s, d, 1, &[E]);
    assert_eq!(0, s.locks(d));
}

#[test]
fn a_scan_ended_early_keeps_a_heap_lock_another_read_took() {
    let mut s = Serializer::default();
    let (r, w) = (rw(&mut s, 1), rw(&mut s, 2));
    let early = s.read_scan(r, HEAP).unwrap().expect("a scan lock");
    let whole = s.read_scan(r, HEAP).unwrap().expect("a scan lock");
    s.end_scan(r, HEAP, whole, None);
    s.end_scan(r, HEAP, early, Some((&StopsEarly::tested(), &[5])));
    assert_eq!(1, s.locks(r));
    s.insert_heap(w, HEAP).unwrap();
    assert_eq!(BTreeSet::from([w]), s.writers_after(r));
}

#[test]
fn the_total_budget_promotes_the_largest_holders_locks() {
    let limits = Limits {
        total: 4,
        ..Limits::default()
    };
    let mut s = Serializer::default();
    s.limit(limits);
    let (big, small, w) = (rw(&mut s, 1), rw(&mut s, 2), rw(&mut s, 3));
    s.read_tuple(small, HEAP, tid(9, 1)).unwrap();
    for slot in 0..3 {
        s.read_tuple(big, HEAP, tid(5, slot)).unwrap();
    }
    assert_eq!(4, s.held());
    s.read_tuple(big, HEAP, tid(6, 0)).unwrap();
    assert_eq!((2, 1), (s.locks(big), s.locks(small)));
    s.write_at(w, HEAP, tid(5, 7)).unwrap();
    assert_eq!(BTreeSet::from([big]), s.readers_before(w));
    for k in 0..4 {
        read_key(&mut s, big, k, &[G]);
    }
    assert!(s.held() <= 4, "{} locks held", s.held());
    s.insert_entry(w, INDEX, (&key(200), G), HEAP).unwrap();
    s.write_at(w, HEAP, tid(6, 9)).unwrap();
    assert_eq!(BTreeSet::from([big]), s.readers_before(w));
}

#[test]
fn begin_reserves_at_the_end_of_a_reservation_and_refuses_once_ids_are_spent() {
    assert_eq!(Assign::Next, assign(Xid::from_raw(5), Xid::from_raw(1025)));
    assert_eq!(
        Assign::Reserve(Xid::from_raw(1025 + RESERVATION)),
        assign(Xid::from_raw(1025), Xid::from_raw(1025))
    );
    assert_eq!(
        Assign::Reserve(Xid::from_raw(u64::MAX)),
        assign(Xid::from_raw(u64::MAX - 3), Xid::from_raw(u64::MAX - 3))
    );
    assert_eq!(
        Assign::Exhausted,
        assign(Xid::from_raw(u64::MAX - 1), Xid::from_raw(u64::MAX))
    );
    assert_eq!(
        Assign::Exhausted,
        assign(Xid::from_raw(u64::MAX), Xid::from_raw(u64::MAX))
    );
}

#[test]
fn begin_assigns_each_id_below_the_sentinels_once_then_refuses() {
    let top = Xid::SENTINELS.iter().min().unwrap().get();
    let mut runs = 0;
    for below in 1..=2 * RESERVATION + 2 {
        let start = Xid::from_raw(top - below);
        for ends in [start, Xid::from_raw(start.get() + below / 2)] {
            let (mut next, mut reserved) = (start, ends);
            let mut assigned = Vec::new();
            loop {
                match assign(next, reserved) {
                    Assign::Next => {
                        assigned.push(next);
                        next = Xid::from_raw(next.get() + 1);
                    }
                    Assign::Reserve(upto) => reserved = upto,
                    Assign::Exhausted => break,
                }
            }
            let every: Vec<Xid> = (start.get()..top).map(Xid::from_raw).collect();
            assert_eq!(
                every, assigned,
                "from {start:?}, a reservation ending at {ends:?}"
            );
            runs += 1;
        }
    }
    assert_eq!(2 * (2 * RESERVATION + 2), runs);
}

#[test]
fn a_snapshot_round_trips_through_its_marker_encoding() {
    let s = Snapshot::new(
        Xid::from_raw(5),
        Xid::from_raw(9),
        vec![Xid::from_raw(5), Xid::from_raw(7)],
    );
    assert_eq!(32, s.encode().len());
    assert_eq!(Some(s.clone()), Snapshot::decode(&s.encode()));
    assert_eq!(None, Snapshot::decode(&s.encode()[..20]));
    let unsorted = Snapshot::new(
        Xid::from_raw(5),
        Xid::from_raw(9),
        vec![Xid::from_raw(5), Xid::from_raw(7)],
    )
    .encode();
    let mut swapped = unsorted.clone();
    swapped[16..24].copy_from_slice(&unsorted[24..32]);
    swapped[24..32].copy_from_slice(&unsorted[16..24]);
    assert_eq!(None, Snapshot::decode(&swapped));
}

#[test]
fn the_serializer_reports_each_snapshot_it_finds_safe_once() {
    let mut s = Serializer::default();
    let at_once = s.begin(Access::ReadOnly);
    assert_eq!(vec![at_once], s.take_safe());
    let (t1, t2) = (rw(&mut s, 1), rw(&mut s, 2));
    let pending = s.begin(Access::Deferrable);
    assert!(s.take_safe().is_empty());
    commit(&mut s, t1).unwrap();
    assert!(s.take_safe().is_empty());
    commit(&mut s, t2).unwrap();
    assert_eq!(vec![pending], s.take_safe());
    assert!(s.take_safe().is_empty());
}

#[test]
fn a_snapshot_found_safe_is_not_reported_once_its_reader_ends() {
    let mut s = Serializer::default();
    let t = rw(&mut s, 1);
    let r = s.begin(Access::ReadOnly);
    s.aborted(t);
    s.aborted(r);
    assert_eq!(Vec::<SerialId>::new(), s.take_safe());
}

#[test]
fn a_writer_is_settled_only_by_an_ended_status_or_a_retained_commit_record() {
    use super::txn::settles;
    let cases = [
        (Some(Status::Committed), false, Some(true)),
        (Some(Status::Committed), true, Some(true)),
        (Some(Status::Aborted), false, Some(false)),
        (Some(Status::Aborted), true, Some(false)),
        (Some(Status::InProgress), false, None),
        (Some(Status::InProgress), true, Some(true)),
        (None, false, None),
        (None, true, Some(true)),
    ];
    for (status, logged, want) in cases {
        assert_eq!(want, settles(status, logged), "{status:?}, logged {logged}");
    }
}
