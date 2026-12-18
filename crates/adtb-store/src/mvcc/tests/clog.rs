use std::collections::{BTreeMap, BTreeSet};

use crate::mvcc::{
    Begun, CommitLog, Fate as Verdict, Hold, Rule, Scope, Status, Transactions, Xid,
};
use crate::storage::{self, Damage, HEADER_LEN, Lsn, PageError, PageKind, Pager, Pid};
use crate::test_world::{PAGE, finished, options};
use crate::testing::{Probe, TxnProbe, writers};
use adtb_sim::{Config, Sim, SimRuntime};
use adtb_testkit::Rng;
use adtb_testkit::common;
use adtb_testkit::damage::{DataFile, Files};
use adtb_testkit::process::run;

const FRAMES: usize = 6;

/// Create a database with a commit log and `heap_pages` scratch pages, returning their ids.
fn setup(sim: &mut Sim, heap_pages: usize) -> (Pid, Vec<Pid>) {
    run(sim, |rt| {
        let pager = Pager::create(rt.clone(), &options(FRAMES)).expect("create");
        let txns = Transactions::create(rt, &pager).expect("commit log");
        let pages = (0..heap_pages)
            .map(|_| {
                pager
                    .allocate(1, PageKind::HeapSlotted, 7)
                    .expect("allocate")
            })
            .collect();
        pager.flush_log();
        (txns.commit_log().root(), pages)
    })
}

fn with_pager<T>(
    sim: &mut Sim,
    root: Pid,
    body: impl FnOnce(&mut Pager<SimRuntime>, &mut Transactions<SimRuntime>) -> T,
) -> T {
    run(sim, |rt| {
        let (mut pager, _) = Pager::open(rt.clone(), &options(FRAMES)).expect("open");
        let mut txns = Transactions::open(rt, &pager, root).expect("open the commit log");
        body(&mut pager, &mut txns)
    })
}

/// What the model knows of one transaction: when it ended, by event number, and how.
#[derive(Default)]
struct Model {
    ended: BTreeMap<Xid, (usize, Status)>,
}

impl Model {
    fn committed_before(&self, x: u64, event: usize) -> bool {
        self.ended
            .get(&Xid(x))
            .is_some_and(|&(at, s)| at < event && s == Status::Committed)
    }
}

struct Held {
    hold: Hold,
    taken: usize,
    reader: Option<Xid>,
    scope: Scope,
}

fn pick(rng: &mut Rng, set: &BTreeSet<Xid>) -> Xid {
    *set.iter()
        .nth(rng.below(set.len() as u64) as usize)
        .unwrap()
}

#[test]
#[expect(clippy::too_many_lines, reason = "split it below the threshold")]
#[expect(clippy::cognitive_complexity, reason = "split its closure")]
fn visibility_through_the_commit_log_matches_a_model() {
    let mut sim = Sim::new(21, Config::default());
    let (root, _) = setup(&mut sim, 0);
    with_pager(&mut sim, root, |pager, txns| {
        let mut rng = Rng::new(0x1234_5678_9abc_def1);
        let mut model = Model::default();
        let mut versions: Vec<(u64, u64)> = Vec::new();
        let mut held: Vec<Held> = Vec::new();
        let mut guards: BTreeMap<Xid, Begun> = BTreeMap::new();
        let mut checks = 0;
        let mut event = 0;
        while TxnProbe::of(txns).next_xid().0 < 3 * txns.commit_log().ids_per_page() {
            event += 1;
            match rng.below(16) {
                0..=3 => {
                    let begun = txns.begin(pager).expect("begin");
                    guards.insert(begun.xid(), begun);
                }
                4..=7 if !txns.running().is_empty() => {
                    let x = pick(&mut rng, &txns.running());
                    let begun = guards.remove(&x).expect("a running id has its guard");
                    if rng.below(3) == 0 {
                        txns.abort(pager, begun).expect("abort");
                        model.ended.insert(x, (event, Status::Aborted));
                    } else {
                        txns.commit(pager, begun).expect("commit").done();
                        model.ended.insert(x, (event, Status::Committed));
                    }
                }
                8 if !txns.running().is_empty() => {
                    let writer = pick(&mut rng, &txns.running());
                    if versions.is_empty() || rng.below(2) == 0 {
                        versions.push((writer.0, 0));
                    } else {
                        let v = rng.below(versions.len() as u64) as usize;
                        if versions[v].1 == 0 {
                            versions[v].1 = writer.0;
                        }
                    }
                }
                9 => {
                    let scope = if rng.below(3) == 0 {
                        Scope::Every
                    } else {
                        Scope::Heaps(BTreeSet::from([rng.below(4) as u32]))
                    };
                    let reader = (!txns.running().is_empty() && rng.below(2) == 0)
                        .then(|| pick(&mut rng, &txns.running()));
                    let hold = txns.take(scope.clone()).unwrap();
                    held.push(Held {
                        hold,
                        taken: event,
                        reader,
                        scope,
                    });
                }
                10 | 13 if !held.is_empty() => {
                    held.swap_remove(rng.below(held.len() as u64) as usize);
                }
                11 if rng.below(16) == 0 => {
                    pager.flush_log();
                    pager.flush_pages(2);
                }
                12 if !held.is_empty() && !versions.is_empty() => {
                    let h = &held[rng.below(held.len() as u64) as usize];
                    for _ in 0..8 {
                        let (xmin, xmax) = versions[rng.below(versions.len() as u64) as usize];
                        let counts =
                            |x: u64| Some(Xid(x)) == h.reader || model.committed_before(x, h.taken);
                        let concurrent = |x: u64| {
                            let aborted = model
                                .ended
                                .get(&Xid(x))
                                .is_some_and(|&(_, s)| s == Status::Aborted);
                            (!counts(x) && !aborted).then_some(Xid(x))
                        };
                        let visible = counts(xmin) && (xmax == 0 || !counts(xmax));
                        let before = match xmax {
                            _ if !counts(xmin) => concurrent(xmin),
                            0 => None,
                            _ => concurrent(xmax),
                        };
                        let reader = txns.reader(pager, &h.hold, h.reader);
                        let seen = reader.sees(&writers(xmin, xmax)).expect("sees");
                        let got = (seen.visible(), reader.before(seen).expect("before"));
                        assert_eq!(
                            (visible, before),
                            got,
                            "version ({xmin}, {xmax}) at {:?} for {:?}",
                            h.hold.snapshot(),
                            h.reader
                        );
                        checks += 1;
                    }
                }
                _ => {}
            }
            for heap in 0..4 {
                if event % 16 != 0 {
                    break;
                }
                let w = txns.watermark(heap);
                for h in &held {
                    if match &h.scope {
                        Scope::Every => true,
                        Scope::Heaps(hs) => hs.contains(&heap),
                    } {
                        assert!(
                            w <= h.hold.snapshot().xmin(),
                            "heap {heap}'s watermark {w:?} passes {:?}",
                            h.hold.snapshot()
                        );
                    }
                }
                assert!(w <= TxnProbe::of(txns).next_xid());
            }
        }
        assert!(
            txns.commit_log().status_pages().len() >= 3,
            "{:?}",
            txns.commit_log()
        );
        assert!(checks > 1000, "{checks} checks");
    });
}

#[test]
fn commit_log_pages_fill_and_page() {
    let mut sim = Sim::new(22, Config::default());
    let (root, _) = setup(&mut sim, 0);
    let mut resolved = BTreeMap::new();
    let (per, cap) = with_pager(&mut sim, root, |pager, _| {
        let mut clog = CommitLog::open(pager, root).expect("open");
        let per = clog.ids_per_page();
        let cap = (PAGE - 40) / 16;
        while clog.directory_pages().len() < 3 {
            let from = clog.reserved_tested();
            clog.reserve(pager, Xid(from.0 + per), from)
                .expect("reserve");
            for k in 0..3 {
                let x = Xid(from.0 + (k * 7919 + from.0 % 13) % per);
                if k == 2 {
                    clog.abort_tested(pager, x).expect("abort");
                    resolved.insert(x, Status::Aborted);
                } else {
                    clog.commit(pager, x).expect("commit");
                    resolved.insert(x, Status::Committed);
                }
            }
            if from.0 % (per * 37) < per {
                pager.checkpoint();
            }
        }
        pager.flush_log();
        assert!(clog.status_pages().len() > 2 * cap);
        (per, cap)
    });
    let reserved = with_pager(&mut sim, root, |pager, txns| {
        let clog = txns.commit_log();
        assert_eq!(3, clog.directory_pages().len());
        for (&x, &s) in &resolved {
            assert_eq!(s, clog.status(pager, x).expect("status"), "{x:?}");
        }
        clog.reserved_tested()
    });
    let bound = Xid(per * (cap as u64 + 5) + 17);
    let freed = with_pager(&mut sim, root, |pager, txns| {
        let before: BTreeSet<Pid> = txns
            .commit_log()
            .status_pages()
            .values()
            .chain(&txns.commit_log().directory_pages())
            .copied()
            .collect();
        txns.truncate(pager, bound).expect("truncate");
        pager.flush_log();
        let clog = txns.commit_log();
        assert_eq!(2, clog.directory_pages().len());
        assert_eq!(bound, clog.bound());
        let after: BTreeSet<Pid> = clog
            .status_pages()
            .values()
            .chain(&clog.directory_pages())
            .copied()
            .collect();
        before
            .difference(&after)
            .copied()
            .collect::<BTreeSet<Pid>>()
    });
    assert_eq!(cap + 5 + 1, freed.len());
    with_pager(&mut sim, root, |pager, txns| {
        let clog = txns.commit_log();
        assert_eq!(bound, clog.bound());
        assert_eq!(reserved, clog.reserved_tested());
        for (&x, &s) in &resolved {
            let want = if x < bound { Status::Committed } else { s };
            assert_eq!(want, clog.status(pager, x).expect("status"), "{x:?}");
        }
        let reused = pager
            .allocate(1, PageKind::HeapSlotted, 7)
            .expect("allocate");
        assert!(freed.contains(&reused), "{reused:?} is not a freed page");
        assert!(pager.verify().findings.is_empty());
    });
}

/// Returns `files` with a byte in the middle of page `pid` of the data file inverted.
fn flipped(mut files: Files, pid: Pid) -> Files {
    let options = options(FRAMES);
    DataFile::new(&options.name, options.page_size as usize).flip(
        &mut files,
        pid,
        PAGE / 2 - HEADER_LEN,
    );
    files
}

#[test]
fn a_damaged_status_page_no_unresolved_id_lies_on_quarantines_the_database() {
    let mut sim = Sim::new(2, Config::default());
    let (root, status) = run(&mut sim, |rt| {
        let pager = Pager::create(rt.clone(), &options(FRAMES)).expect("create");
        let txns = Transactions::create(rt, &pager).expect("commit log");
        while TxnProbe::of(&txns).next_xid().0 < 2 * txns.commit_log().ids_per_page() {
            let begun = txns.begin(&pager).expect("begin");
            txns.abort(&pager, begun).expect("abort");
        }
        pager.flush_log();
        pager.flush_pages(usize::MAX);
        pager.checkpoint();
        let clog = txns.commit_log();
        (clog.root(), clog.status_pages()[&0])
    });
    let mut sim = Sim::with_files(2, Config::default(), flipped(sim.files(), status));
    finished(&mut sim, |rt| {
        let (pager, _) = Pager::open(rt.clone(), &options(FRAMES)).expect("open");
        let txns = Transactions::open(rt, &pager, root).expect("the commit log opens");
        assert_eq!(
            Some(status),
            TxnProbe::of(&txns).commit_log_damage().map(|e| e.pid)
        );
    });
}

/// What the fate model knows besides each transaction's end: the commit time the record of the
/// window holds for each committed transaction, and the snapshots held.
struct Histories<'a> {
    model: &'a Model,
    times: &'a BTreeMap<Xid, u64>,
    held: &'a [Held],
    versions: &'a [(u64, u64)],
}

/// The distinct versions met under each rule with each fate, and those the window kept that
/// `Current` and `Moving` judged apart.
#[derive(Default)]
struct Met {
    pairs: BTreeMap<(&'static str, &'static str), BTreeSet<usize>>,
    kept: BTreeSet<usize>,
}

impl Histories<'_> {
    fn ended(&self, x: u64) -> Option<Status> {
        self.model.ended.get(&Xid(x)).map(|&(_, s)| s)
    }

    /// Returns whether the window bounded by `cutoff` keeps a version once it is dead: its
    /// inserter committed, and another transaction deleted it and committed at or after `cutoff`.
    fn window_keeps(&self, (xmin, xmax): (u64, u64), cutoff: Option<u64>) -> bool {
        xmax != 0
            && xmax != xmin
            && self.ended(xmin) == Some(Status::Committed)
            && self.deleted_within((xmin, xmax), cutoff)
    }

    /// Returns whether the version's deleter committed at or after `cutoff`.
    fn deleted_within(&self, (_, xmax): (u64, u64), cutoff: Option<u64>) -> bool {
        let time = self.times.get(&Xid(xmax));
        cutoff.is_some_and(|c| time.is_some_and(|&t| t >= c))
    }

    fn live(&self, heap: u32) -> impl Iterator<Item = &Held> {
        self.held.iter().filter(move |h| match &h.scope {
            Scope::Every => true,
            Scope::Heaps(hs) => hs.contains(&heap),
        })
    }

    /// Check what `fate` claims of a version of heap `heap` against the snapshots that hold it
    /// and the transactions' ends.
    fn check_visibility(&self, fate: Verdict, (xmin, xmax): (u64, u64), heap: u32, at: &str) {
        let sees = |h: &Held| {
            let counts =
                |x: u64| Some(Xid(x)) == h.reader || self.model.committed_before(x, h.taken);
            counts(xmin) && (xmax == 0 || !counts(xmax))
        };
        match fate {
            Verdict::Remove => {
                assert!(
                    self.live(heap).all(|h| !sees(h)),
                    "{at} is removed, yet a live snapshot sees it"
                );
                assert!(
                    self.ended(xmin) == Some(Status::Aborted)
                        || (xmax != 0 && self.ended(xmax) == Some(Status::Committed)),
                    "{at} is removed, yet a later snapshot may see it"
                );
            }
            Verdict::AllVisible => {
                assert!(
                    self.live(heap).all(sees),
                    "{at} is all-visible, yet a live snapshot misses it"
                );
                assert!(
                    xmax == 0 && self.ended(xmin) == Some(Status::Committed),
                    "{at} is all-visible, yet a later snapshot may miss it"
                );
            }
            Verdict::Clear => assert!(
                xmax != 0 && self.ended(xmax) == Some(Status::Aborted),
                "{at} is cleared, yet its deleter did not abort"
            ),
            Verdict::Keep => {}
        }
    }

    /// Judge every version of heap `heap` under `Current`, `Moving` and `Past` with `cutoff`, and
    /// by the horizon on-access pruning takes now, and check each verdict against the model.
    #[expect(clippy::too_many_arguments, reason = "group its arguments")]
    fn check(
        &self,
        pager: &Pager<SimRuntime>,
        txns: &Transactions<SimRuntime>,
        heap: u32,
        cutoff: Option<u64>,
        event: usize,
        met: &mut Met,
    ) {
        let now = txns.horizon_now(heap);
        let now_cutoff = txns.cutoff();
        let current = txns.horizon_fixed(heap, cutoff, Rule::Current);
        let moving = txns.horizon_fixed(heap, cutoff, Rule::Moving);
        let past = txns.horizon_fixed(heap, cutoff, Rule::Past);
        let oldest = txns.running().first().copied();
        let watermark = self
            .live(heap)
            .map(|h| h.hold.snapshot().xmin())
            .chain(oldest)
            .fold(TxnProbe::of(txns).next_xid(), Xid::min);
        for (n, &v) in self.versions.iter().enumerate() {
            let (xmin, xmax) = v;
            let at = format!("event {event}: version ({xmin}, {xmax}) in heap {heap}");
            let fate = |h| txns.fate(pager, &writers(xmin, xmax), h).expect("fate");
            let (f_now, f_current, f_moving, f_past) =
                (fate(&now), fate(&current), fate(&moving), fate(&past));
            for f in [f_now, f_current, f_moving] {
                self.check_visibility(f, v, heap, &at);
            }
            for (f, c) in [(f_now, now_cutoff), (f_current, cutoff)] {
                assert!(
                    f != Verdict::Remove || !self.window_keeps(v, c),
                    "{at} is removed under Current, yet the window bounded by {c:?} keeps it"
                );
            }
            let dead = self.ended(xmin) == Some(Status::Committed)
                && xmax != 0
                && self.ended(xmax) == Some(Status::Committed)
                && Xid(xmax) < watermark;
            let kept = dead && self.window_keeps(v, cutoff);
            assert_eq!(
                kept,
                f_current != f_moving,
                "{at}: Current judged {f_current:?} and Moving {f_moving:?} under {cutoff:?}"
            );
            if kept {
                assert_eq!(
                    (Verdict::Keep, Verdict::Remove),
                    (f_current, f_moving),
                    "{at}"
                );
                met.kept.insert(n);
            }
            assert_eq!(
                self.deleted_within(v, cutoff),
                f_past == Verdict::Keep,
                "{at}: Past judged {f_past:?} under {cutoff:?}"
            );
            for (rule, f) in [
                ("current", f_current),
                ("moving", f_moving),
                ("past", f_past),
            ] {
                met.pairs.entry((rule, name(f))).or_default().insert(n);
            }
        }
    }
}

fn name(f: Verdict) -> &'static str {
    match f {
        Verdict::Remove => "remove",
        Verdict::AllVisible => "all-visible",
        Verdict::Clear => "clear",
        Verdict::Keep => "keep",
    }
}

#[test]
#[expect(clippy::too_many_lines, reason = "split it below the threshold")]
#[expect(clippy::cognitive_complexity, reason = "split its closure")]
fn fate_matches_a_model_of_random_histories() {
    let mut sim = Sim::new(23, Config::default());
    let (root, _) = setup(&mut sim, 0);
    with_pager(&mut sim, root, |pager, txns| {
        let past = crate::mvcc::Past::create(pager, 9).expect("record of the window");
        let window = std::time::Duration::from_millis(5);
        txns.keep_history(pager, past, window)
            .expect("keep history");
        let mut rng = Rng::new(0x0f1e_2d3c_4b5a_6978);
        let mut model = Model::default();
        let mut times: BTreeMap<Xid, u64> = BTreeMap::new();
        let mut versions: Vec<(u64, u64)> = Vec::new();
        let mut held: Vec<Held> = Vec::new();
        let mut guards: BTreeMap<Xid, Begun> = BTreeMap::new();
        let mut met = Met::default();
        for event in 1..6000 {
            match rng.below(16) {
                0..=3 => {
                    let begun = txns.begin(pager).expect("begin");
                    guards.insert(begun.xid(), begun);
                }
                4..=7 if !txns.running().is_empty() => {
                    let x = pick(&mut rng, &txns.running());
                    let begun = guards.remove(&x).expect("a running id has its guard");
                    if rng.below(3) == 0 {
                        txns.abort(pager, begun).expect("abort");
                        model.ended.insert(x, (event, Status::Aborted));
                    } else {
                        txns.commit(pager, begun).expect("commit").done();
                        model.ended.insert(x, (event, Status::Committed));
                        let record = txns.history().expect("history is kept");
                        let time = record.committed_at(pager, x).expect("commit time");
                        times.insert(x, time.expect("a commit records its time"));
                    }
                    held.retain(|h| h.reader != Some(x));
                }
                8 | 9 if !txns.running().is_empty() => {
                    let writer = pick(&mut rng, &txns.running());
                    if versions.is_empty() || rng.below(2) == 0 {
                        versions.push((writer.0, 0));
                    } else {
                        let v = rng.below(versions.len() as u64) as usize;
                        if versions[v].1 == 0 {
                            versions[v].1 = writer.0;
                        }
                    }
                }
                10 | 11 => {
                    let scope = if rng.below(3) == 0 {
                        Scope::Every
                    } else {
                        Scope::Heaps(BTreeSet::from([rng.below(4) as u32]))
                    };
                    let reader = (!txns.running().is_empty() && rng.below(2) == 0)
                        .then(|| pick(&mut rng, &txns.running()));
                    let hold = txns.take(scope.clone()).unwrap();
                    held.push(Held {
                        hold,
                        taken: event,
                        reader,
                        scope,
                    });
                }
                12 | 13 if !held.is_empty() => {
                    held.swap_remove(rng.below(held.len() as u64) as usize);
                }
                14 if !versions.is_empty() => {
                    let cutoff = match rng.below(4) {
                        0 => None,
                        _ if times.is_empty() => txns.cutoff(),
                        _ => {
                            let pick = rng.below(times.len() as u64) as usize;
                            times.values().nth(pick).copied()
                        }
                    };
                    let histories = Histories {
                        model: &model,
                        times: &times,
                        held: &held,
                        versions: &versions,
                    };
                    let heap = rng.below(4) as u32;
                    histories.check(pager, txns, heap, cutoff, event, &mut met);
                }
                _ => {}
            }
        }
        let distinct: BTreeSet<u64> = times.values().copied().collect();
        assert!(distinct.len() > 10, "commit times {distinct:?}");
        let fates = ["remove", "clear", "keep", "all-visible"];
        let pairs = fates
            .iter()
            .flat_map(|&f| [("current", f), ("moving", f)])
            .chain([("past", "remove"), ("past", "keep")]);
        for (rule, f) in pairs {
            let n = met.pairs.get(&(rule, f)).map_or(0, BTreeSet::len);
            assert!(n >= 5, "{n} distinct versions judged {f} under {rule}");
        }
        assert_eq!(10, met.pairs.len(), "{:?}", met.pairs.keys());
        assert!(
            !met.kept.is_empty(),
            "no version met was kept by the window"
        );
    });
}

#[test]
fn a_dropped_hold_releases_its_heaps() {
    let mut sim = Sim::new(5, Config::default());
    let (root, _) = setup(&mut sim, 0);
    with_pager(&mut sim, root, |pager, txns| {
        let begun = txns.begin(pager).expect("begin");
        let x = begun.xid();
        let hold = txns
            .take(Scope::Heaps(BTreeSet::from([1])))
            .expect("a snapshot");
        txns.commit(pager, begun).expect("commit").done();
        let next = TxnProbe::of(txns).next_xid();
        assert_eq!(x, txns.watermark(1));
        drop(hold);
        assert_eq!(next, txns.watermark(1));
    });
}

#[test]
fn a_reader_keeps_the_hold_it_was_built_from_until_it_drops() {
    let mut sim = Sim::new(5, Config::default());
    let (root, _) = setup(&mut sim, 0);
    with_pager(&mut sim, root, |pager, txns| {
        let begun = txns.begin(pager).expect("begin");
        let x = begun.xid();
        let hold = txns
            .take(Scope::Heaps(BTreeSet::from([1])))
            .expect("a snapshot");
        let reader = txns.reader(pager, &hold, None);
        txns.commit(pager, begun).expect("commit").done();
        let next = TxnProbe::of(txns).next_xid();
        drop(hold);
        let kept = txns.watermark(1);
        drop(reader);
        assert_eq!((x, next), (kept, txns.watermark(1)));
    });
}

#[test]
fn a_dropped_guard_aborts_its_id_and_holds_back_no_later_snapshot() {
    let mut sim = Sim::new(6, Config::default());
    let (root, _) = setup(&mut sim, 0);
    with_pager(&mut sim, root, |pager, txns| {
        let begun = txns.begin(pager).expect("begin");
        let x = begun.xid();
        drop(begun);
        let hold = txns
            .take(Scope::Heaps(BTreeSet::from([1])))
            .expect("a snapshot");
        let next = TxnProbe::of(txns).next_xid();
        let got = (
            txns.running(),
            txns.watermark(1),
            txns.recorded(pager, x),
            txns.unrecorded_aborts(),
        );
        assert_eq!((BTreeSet::new(), next, Ok(Status::Aborted), 0), got);
        drop(hold);
    });
}

/// Returns the status page of the id `begun` holds and the id's index on it.
fn status_slot(txns: &Transactions<SimRuntime>, begun: &Begun) -> (Pid, usize) {
    let clog = txns.commit_log();
    let (n, i) = super::super::clog::locate(begun.xid(), clog.ids_per_page());
    (clog.status_pages()[&n], i)
}

#[test]
fn a_guard_dropped_when_its_abort_record_fails_takes_its_id_out_of_running() {
    let mut sim = Sim::new(7, Config::default());
    let (root, _) = setup(&mut sim, 0);
    let (status, i) = with_pager(&mut sim, root, |pager, txns| {
        let begun = txns.begin(pager).expect("begin");
        let (status, i) = status_slot(txns, &begun);
        pager.flush_log();
        pager.flush_pages(usize::MAX);
        let damage = pager.plant_damage(status, Damage::Checksum);
        drop(begun);
        let next = TxnProbe::of(txns).next_xid();
        let got = (
            txns.running(),
            txns.watermark(1),
            txns.unrecorded_aborts(),
            pager.whole_cause(),
        );
        assert_eq!((BTreeSet::new(), next, 1, Some(damage)), got);
        (status, i)
    });
    let files = sim.files();
    let page = DataFile::new(&options(FRAMES).name, PAGE).page(&files, status);
    assert_eq!(
        Ok(Status::InProgress),
        super::super::clog::status_at(page, i)
    );
}

#[test]
fn a_guard_dropped_in_a_panic_bounds_the_next_reservation_and_its_id_recovers_as_aborted() {
    let mut sim = Sim::new(9, Config::default());
    let (root, _) = setup(&mut sim, 0);
    let (x, before) = with_pager(&mut sim, root, |pager, txns| {
        let begun = txns.begin(pager).expect("begin");
        let x = begun.xid();
        let unwound = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
            let _held = begun;
            panic!("the holder of the guard panics");
        }));
        let panicked = unwound.is_err();
        let got = (
            panicked,
            txns.running(),
            txns.recorded(pager, x),
            txns.unrecorded_aborts(),
        );
        let reserved = txns.commit_log().reserved_tested();
        while TxnProbe::of(txns).next_xid() <= reserved {
            let later = txns.begin(pager).expect("begin");
            txns.commit(pager, later).expect("commit").done();
        }
        pager.flush_log();
        let page = pager.read(root).expect("the root page");
        let resolved = super::super::clog::Root::read(&page).map(|r| r.resolved());
        (x, (got, resolved))
    });
    let unresolved = (true, BTreeSet::new(), Ok(Status::InProgress), 1);
    assert_eq!((unresolved, Ok(x)), before);
    let after = with_pager(&mut sim, root, |pager, txns| txns.recorded(pager, x));
    assert_eq!(Ok(Status::Aborted), after);
}

#[test]
fn a_guard_dropped_after_its_pager_closes_releases_its_id_and_writes_nothing() {
    let mut sim = Sim::new(10, Config::default());
    let (root, scratch) = setup(&mut sim, 2 * FRAMES);
    finished(&mut sim, |rt| {
        let (pager, _) = Pager::open(rt.clone(), &options(FRAMES)).expect("open");
        let txns = Transactions::open(rt.clone(), &pager, root).expect("open the commit log");
        let begun = txns.begin(&pager).expect("begin");
        let (status, _) = status_slot(&txns, &begun);
        pager.flush_pages(usize::MAX);
        for &pid in &scratch {
            drop(pager.read(pid).expect("a scratch page"));
        }
        assert!(
            pager.try_optimistic(status).is_none(),
            "the status page is evicted"
        );
        pager.close();
        let closed = rt.files();
        drop(begun);
        let got = (
            txns.running(),
            txns.unrecorded_aborts(),
            rt.files() == closed,
        );
        assert_eq!((BTreeSet::new(), 1, true), got);
    });
}

#[test]
fn a_failed_commit_takes_its_id_out_of_running_and_returns_the_commit_failure() {
    let mut sim = Sim::new(8, Config::default());
    let (root, _) = setup(&mut sim, 0);
    with_pager(&mut sim, root, |pager, txns| {
        let begun = txns.begin(pager).expect("begin");
        let (status, _) = status_slot(txns, &begun);
        let damage = pager.plant_damage(status, Damage::Checksum);
        let committed = txns.commit(pager, begun).map(|c| c.lsn());
        let got = (committed, txns.running(), txns.unrecorded_aborts());
        let refused = crate::mvcc::Error::Corrupt(damage);
        assert_eq!((Err(refused), BTreeSet::new(), 1), got);
    });
}

/// A call of the transactions layer that reads the commit log at runtime.
#[derive(Clone, Copy, Debug)]
enum ClogRead {
    /// A begin that reserves ids.
    Reserve,
    Commit,
    Abort,
    Status,
    /// A truncation pass finding the first id not committed.
    Scan,
    /// A truncation pass truncating below the bound the pass before it set aside.
    Truncate,
}

/// What a call of a [`ClogRead`] failed with.
#[derive(Debug, PartialEq, Eq)]
enum Failed {
    Txn(crate::mvcc::Error),
    Status(crate::mvcc::StatusError),
}

fn txn<T>(r: Result<T, crate::mvcc::Error>) -> Result<(), Failed> {
    r.map(drop).map_err(Failed::Txn)
}

impl ClogRead {
    /// Run what the call needs, then `arm`, then the call.
    fn call(
        self,
        pager: &Pager<SimRuntime>,
        txns: &Transactions<SimRuntime>,
        arm: impl FnOnce(),
    ) -> Result<(), Failed> {
        let commit = || {
            let begun = txns.begin(pager).expect("begin");
            let x = begun.xid();
            txns.commit(pager, begun).expect("commit").done();
            x
        };
        let swept = || TxnProbe::of(txns).next_xid();
        match self {
            ClogRead::Reserve => {
                arm();
                txn(txns.begin(pager))
            }
            ClogRead::Commit | ClogRead::Abort => {
                let begun = txns.begin(pager).expect("begin");
                arm();
                match self {
                    ClogRead::Commit => {
                        txn(txns.commit(pager, begun).map(crate::mvcc::Committed::done))
                    }
                    _ => txn(txns.abort(pager, begun)),
                }
            }
            ClogRead::Status => {
                let x = commit();
                arm();
                (txns.status_tested(pager, x).map(drop)).map_err(Failed::Status)
            }
            ClogRead::Scan => {
                commit();
                arm();
                txn(txns.truncate_swept(pager, swept()))
            }
            ClogRead::Truncate => {
                commit();
                txns.truncate_swept(pager, swept())
                    .expect("a bound set aside");
                arm();
                txn(txns.truncate_swept(pager, swept()))
            }
        }
    }
}

/// Evict every page of the commit log, then fail each read of one from now on. Returns the log of
/// the reads failed.
fn fail_clog_reads(
    rt: &SimRuntime,
    pager: &Pager<SimRuntime>,
    txns: &Transactions<SimRuntime>,
    scratch: &[Pid],
) -> adtb_sim::OpLog {
    use crate::runtime::{IoError, OpKind};
    use adtb_sim::{Action, Match, Plan};
    pager.flush_log();
    pager.flush_pages(usize::MAX);
    for &pid in scratch {
        drop(pager.read(pid).expect("a scratch page"));
    }
    let file = DataFile::new(crate::test_world::NAME, PAGE);
    let read = |p: Pid| {
        Match::kind(OpKind::Read)
            .path(crate::test_world::NAME)
            .covers(file.range(p).start as u64)
    };
    let strike = Match::any_of(txns.commit_log().pages().into_iter().map(read));
    let struck = rt.logged(strike.clone());
    rt.plan(Plan::new().rule(strike, Action::Fail(IoError::Failed)));
    struck
}

/// A read of a commit log page the device fails is no damage: the call that needed it fails
/// naming the page, nothing is refused whole or recorded, and the call succeeds once the read
/// does. Space: each call of the transactions layer that reads the commit log, every page of the
/// commit log failing to read.
#[test]
fn a_commit_log_read_the_device_fails_refuses_nothing_and_is_read_again() {
    use adtb_sim::Plan;
    let kinds = [
        ClogRead::Reserve,
        ClogRead::Commit,
        ClogRead::Abort,
        ClogRead::Status,
        ClogRead::Scan,
        ClogRead::Truncate,
    ];
    for kind in kinds {
        let mut sim = Sim::new(11, Config::default());
        let (root, scratch) = setup(&mut sim, 2 * FRAMES);
        finished(&mut sim, |rt| {
            let (pager, _) = Pager::open(rt.clone(), &options(FRAMES)).expect("open");
            let txns = Transactions::open(rt.clone(), &pager, root).expect("open the commit log");
            let mut struck = None;
            let arm = || struck = Some(fail_clog_reads(&rt, &pager, &txns, &scratch));
            let failed = kind.call(&pager, &txns, arm);
            rt.plan(Plan::new());
            let first = struck.expect("armed").entries().first().map(|op| {
                let at = op.offset().expect("a read has an offset");
                Pid(at / PAGE as u64)
            });
            let unread = PageError {
                pid: first.unwrap_or_else(|| panic!("{kind:?} reads the commit log")),
                damage: Damage::Unreadable,
            };
            let want = match kind {
                ClogRead::Status => Failed::Status(crate::mvcc::StatusError::Page(unread)),
                _ => Failed::Txn(crate::mvcc::Error::Unread(unread)),
            };
            let probe = Probe::of(&pager);
            let got = (
                failed,
                pager.whole_cause(),
                probe.refusals(),
                probe.records().pages().clone(),
            );
            let none = BTreeMap::new();
            assert_eq!((Err(want), None, none.clone(), none), got, "{kind:?}");
            assert_eq!(Ok(()), kind.call(&pager, &txns, || {}), "{kind:?} again");
            pager.close();
        });
    }
}

/// An id whose end went unrecorded, with no owner left to record it, aborts at the next
/// truncation pass and releases the commit log at the one after. Space: each way to leave an id
/// unresolved (an abort, and a commit then its abort, whose record fails to read the status page,
/// and a guard dropped on a panicking thread), n and 2n ids of each.
#[test]
fn an_unresolved_id_aborts_and_releases_the_commit_log_within_two_truncation_passes() {
    use crate::mvcc::Error;
    for n in [2, 4] {
        let mut sim = Sim::new(12, Config::default());
        let (root, scratch) = setup(&mut sim, 2 * FRAMES);
        finished(&mut sim, |rt| {
            let (pager, _) = Pager::open(rt.clone(), &options(FRAMES)).expect("open");
            let txns = Transactions::open(rt.clone(), &pager, root).expect("open the commit log");
            let mut left = Vec::new();
            for way in (0..3).cycle().take(3 * n) {
                let begun = txns.begin(&pager).expect("begin");
                left.push(begun.xid());
                let (pid, _) = status_slot(&txns, &begun);
                let unread = Err(Error::Unread(PageError {
                    pid,
                    damage: Damage::Unreadable,
                }));
                if way == 2 {
                    let unwound = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        let _held = begun;
                        panic!("the holder of the guard panics");
                    }));
                    let message = unwound
                        .err()
                        .and_then(|p| p.downcast_ref::<&str>().copied());
                    assert_eq!(Some("the holder of the guard panics"), message, "n {n}");
                    continue;
                }
                drop(fail_clog_reads(&rt, &pager, &txns, &scratch));
                let end = match way {
                    0 => txns.abort(&pager, begun).map(drop),
                    _ => txns.commit(&pager, begun).map(drop),
                };
                rt.plan(adtb_sim::Plan::new());
                assert_eq!(unread, end, "n {n}: way {way}");
            }
            let recorded = || {
                left.iter()
                    .map(|&x| txns.recorded(&pager, x))
                    .collect::<Vec<_>>()
            };
            let unresolved = recorded();
            let next = TxnProbe::of(&txns).next_xid();
            txns.truncate_swept(&pager, next).expect("the first pass");
            let aborted = recorded();
            txns.truncate_swept(&pager, next).expect("the second pass");
            let bound = txns
                .truncate_swept(&pager, next)
                .expect("the third pass")
                .bound();
            let want = |s| vec![Ok(s); 3 * n];
            let got = (unresolved, aborted, bound);
            assert_eq!(
                (want(Status::InProgress), want(Status::Aborted), next),
                got,
                "n {n}"
            );
            pager.close();
        });
    }
}

const PAGER: DataFile = DataFile::new(crate::test_world::NAME, PAGE);

/// Returns `files` with page `pid` of `data` set to its bytes in `from`.
fn reverted(mut files: Files, from: &Files, pid: Pid, data: DataFile) -> Files {
    data.replace(&mut files, pid, data.page(from, pid));
    files
}

#[derive(Clone, Copy, Debug)]
enum Op {
    Commit,
    Abort,
}

const SEQUENCE: [Op; 4] = [Op::Commit, Op::Abort, Op::Commit, Op::Commit];

#[derive(Clone, Copy, Debug)]
enum End {
    Close,
    Crash,
}

/// What one process of the sweep leaves: the commit log's root, its one status page, and each id
/// it assigned with the status it must read after a reopen.
type Session = (Pid, Pid, Vec<(Xid, Status)>);

/// Run `ops` on the commit log rooted at `root`, or a new one, leave one more id running, force the
/// log, which acknowledges each commit, write every page, and end as `end` says.
fn session(sim: &mut Sim, root: Option<Pid>, ops: &[Op], end: End) -> Session {
    let mut out = None;
    let mut body = |rt: &SimRuntime| {
        let options = options(FRAMES);
        let (pager, txns) = match root {
            None => {
                let pager = Pager::create(rt.clone(), &options).unwrap();
                let txns = Transactions::create(rt.clone(), &pager).unwrap();
                (pager, txns)
            }
            Some(root) => {
                let (pager, _) = Pager::open(rt.clone(), &options).unwrap();
                let txns = Transactions::open(rt.clone(), &pager, root).unwrap();
                (pager, txns)
            }
        };
        let mut ids = Vec::new();
        for op in ops {
            let begun = txns.begin(&pager).unwrap();
            let x = begun.xid();
            let status = match op {
                Op::Commit => txns.commit(&pager, begun).map(|_| Status::Committed),
                Op::Abort => txns.abort(&pager, begun).map(|_| Status::Aborted),
            };
            ids.push((x, status.unwrap()));
        }
        let left = txns.begin(&pager).unwrap();
        ids.push((left.xid(), Status::Aborted));
        std::mem::forget(left);
        pager.flush_log();
        let clog = txns.commit_log();
        assert_eq!(1, clog.status_pages().len(), "one status page");
        out = Some((clog.root(), clog.status_pages()[&0], ids));
        drop(clog);
        match end {
            End::Close => pager.close(),
            End::Crash => {
                pager.flush_pages(usize::MAX);
                pager.checkpoint();
            }
        }
    };
    match end {
        End::Close => finished(sim, |rt| body(&rt)),
        End::Crash => common::run_then_crash(sim, Box::new(|rt, _| body(rt))),
    }
    out.unwrap()
}

/// Returns the status of each of `ids` after an open of the commit log rooted at `root` in `files`,
/// through the transactions layer and through the commit log alone.
fn statuses_after_restart(seed: u64, files: &Files, root: Pid, ids: &[Xid]) -> [Vec<Status>; 2] {
    [false, true].map(|alone| {
        let mut sim = Sim::with_files(seed, Config::default(), files.clone());
        let mut out = None;
        finished(&mut sim, |rt| {
            let (pager, _) = Pager::open(rt.clone(), &options(FRAMES)).unwrap();
            out = Some(if alone {
                let clog = CommitLog::open(&pager, root).unwrap();
                ids.iter()
                    .map(|&x| clog.status(&pager, x).unwrap())
                    .collect()
            } else {
                let txns = Transactions::open(rt, &pager, root).unwrap();
                ids.iter()
                    .map(|&x| txns.recorded(&pager, x).unwrap())
                    .collect()
            });
        });
        out.unwrap()
    })
}

#[test]
fn every_point_a_written_status_change_is_lost_at_keeps_exactly_the_acknowledged_commits() {
    let mut reached = 0;
    for end in [End::Close, End::Crash] {
        for k in 0..SEQUENCE.len() {
            let mut sim = Sim::new(k as u64, Config::default());
            let (root, page, mut ids) = session(&mut sim, None, &SEQUENCE[..k], End::Close);
            let before = sim.files();
            let (_, _, later) = session(&mut sim, Some(root), &SEQUENCE[k..], end);
            ids.extend(later);
            let files = reverted(sim.files(), &before, page, PAGER);
            assert_ne!(
                files,
                sim.files(),
                "{end:?}, op {k}: the revert loses a write"
            );
            let (xs, want): (Vec<Xid>, Vec<Status>) = ids.into_iter().unzip();
            let got = statuses_after_restart(k as u64, &files, root, &xs);
            assert_eq!([want.clone(), want], got, "{end:?}, lost from op {k}");
            reached += 1;
        }
    }
    assert_eq!(2 * SEQUENCE.len(), reached);
}

/// Returns the files of a commit log whose status page was last written in the first log segment,
/// then `commits` commits, each forced alone, and one id left running, with every write of the
/// status page after the first segment lost; the root, the status page and each id with the status
/// it must read.
fn lost_past_the_first_segment(commits: usize) -> (Files, Pid, Pid, Vec<(Xid, Status)>) {
    let options = options(FRAMES);
    let mut sim = Sim::new(5, Config::default());
    let mut out = None;
    finished(&mut sim, |rt| {
        let pager = Pager::create(rt.clone(), &options).unwrap();
        let txns = Transactions::create(rt, &pager).unwrap();
        let scratch = pager.allocate(1, PageKind::HeapSlotted, 7).unwrap();
        let begun = txns.begin(&pager).unwrap();
        txns.commit(&pager, begun).unwrap().done();
        while Probe::of(&pager).appended().0 <= options.segment_size {
            pager.update(&[scratch], |p| p[0][HEADER_LEN] ^= 1).unwrap();
            pager.flush_log();
        }
        let clog = txns.commit_log();
        out = Some((clog.root(), clog.status_pages()[&0]));
        drop(clog);
        pager.close();
    });
    let (root, page) = out.unwrap();
    let before = sim.files();
    let mut ids = Vec::new();
    finished(&mut sim, |rt| {
        let (pager, _) = Pager::open(rt.clone(), &options).unwrap();
        let txns = Transactions::open(rt, &pager, root).unwrap();
        for _ in 0..commits {
            let begun = txns.begin(&pager).unwrap();
            let x = begun.xid();
            txns.commit(&pager, begun).unwrap().done();
            pager.flush_log();
            ids.push((x, Status::Committed));
        }
        let left = txns.begin(&pager).unwrap();
        ids.push((left.xid(), Status::Aborted));
        std::mem::forget(left);
        pager.close();
    });
    (reverted(sim.files(), &before, page, PAGER), root, page, ids)
}

/// Returns `files` without the log segment starting at `base`.
fn without_segment(mut files: Files, base: u64) -> Files {
    let path = format!("{}/{base:016x}", options(FRAMES).log_dir());
    assert!(files.remove(&path).is_some(), "{path} is a segment");
    files
}

/// Space: a status page that lost its writes after the first segment, its log without the first
/// segment, which holds none of the lost writes' records, or without a later one that does.
#[test]
fn a_status_page_settles_from_the_log_it_keeps_and_is_unproven_past_a_missing_segment() {
    let segment = options(FRAMES).segment_size;
    let (files, root, _, ids) = lost_past_the_first_segment(3);
    let files = without_segment(files, 0);
    let (xs, want): (Vec<Xid>, Vec<Status>) = ids.into_iter().unzip();
    assert_eq!(
        [want.clone(), want],
        statuses_after_restart(5, &files, root, &xs)
    );

    let commits = (segment / 512) as usize + 16;
    let (files, root, page, ids) = lost_past_the_first_segment(commits);
    let files = without_segment(files, segment);
    let damage = PageError {
        pid: page,
        damage: Damage::LogUnproven { at: Lsn(segment) },
    };
    let mut sim = Sim::with_files(5, Config::default(), files);
    finished(&mut sim, |rt| {
        let (pager, _) = Pager::open(rt.clone(), &options(FRAMES)).unwrap();
        assert_eq!(Some(damage), CommitLog::open(&pager, root).err());
        let txns = Transactions::open(rt, &pager, root).unwrap();
        assert_eq!(Some(damage), TxnProbe::of(&txns).commit_log_damage());
        let clog = txns.commit_log();
        let got: Vec<Status> = ids
            .iter()
            .map(|&(x, _)| clog.status(&pager, x).unwrap())
            .collect();
        assert_eq!(vec![Status::InProgress; ids.len()], got);
    });
}

#[test]
fn a_status_page_reverted_to_an_older_page_at_its_pid_is_refused() {
    let options = options(FRAMES);
    let mut sim = Sim::new(8, Config::default());
    let mut first = None;
    finished(&mut sim, |rt| {
        let pager = Pager::create(rt, &options).unwrap();
        let mut clog = CommitLog::create(&pager).unwrap();
        let per = clog.ids_per_page();
        clog.reserve(&pager, Xid(per), Xid::FIRST).unwrap();
        for x in 1..per {
            clog.abort_tested(&pager, Xid(x)).unwrap();
        }
        clog.reserve(&pager, Xid(2 * per), Xid(per)).unwrap();
        let old = clog.status_pages()[&0];
        clog.truncate_tested(&pager, Xid(per)).unwrap();
        first = Some((clog.root(), old, per));
        pager.close();
    });
    let (root, old, per) = first.unwrap();
    let before = sim.files();
    let committed = Xid(2 * per + 5);
    finished(&mut sim, |rt| {
        let (pager, _) = Pager::open(rt, &options).unwrap();
        let mut clog = CommitLog::open(&pager, root).unwrap();
        clog.reserve(&pager, Xid(3 * per), Xid(per)).unwrap();
        assert_eq!(
            old,
            clog.status_pages()[&2],
            "the new status page reuses the freed pid"
        );
        clog.commit(&pager, committed).unwrap();
        clog.reserve(&pager, Xid(4 * per), Xid(per)).unwrap();
        pager.close();
    });
    let lsn = |f: &Files| storage::lsn(PAGER.page(f, old));
    let damage = PageError {
        pid: old,
        damage: Damage::Stale {
            expected: lsn(&sim.files()),
            found: lsn(&before),
        },
    };
    let files = reverted(sim.files(), &before, old, PAGER);
    let mut sim = Sim::with_files(8, Config::default(), files);
    finished(&mut sim, |rt| {
        let (pager, _) = Pager::open(rt.clone(), &options).unwrap();
        assert_eq!(Some(damage), CommitLog::open(&pager, root).err());
        let txns = Transactions::open(rt, &pager, root).unwrap();
        assert_eq!(Some(damage), TxnProbe::of(&txns).commit_log_damage());
        assert_eq!(
            Some(&damage.damage),
            Probe::of(&pager).records().pages().get(&old)
        );
        let intact = Xid(3 * per + 1);
        let status = txns.commit_log().status(&pager, intact);
        assert_eq!(Ok(Status::InProgress), status, "{intact:?} on page 3");
    });
}
