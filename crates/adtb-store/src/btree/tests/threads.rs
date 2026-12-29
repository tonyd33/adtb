use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::ops::{Bound, Range};
use std::sync::atomic::Ordering::Relaxed;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize};
use std::sync::{Arc, Mutex};

use crate::btree::node::{self, Item};
use crate::btree::tree::node_of;
use crate::btree::{BTree, Entries, Error};
use crate::runtime::{Entropy, Threads};
use crate::storage::{PageKind, Pager, Pid, Walk, kind};
use adtb_sim::{Config, Recording, Sim, SimRuntime};
use adtb_sys::runtime::Faults;

use crate::test_world as harness;
use adtb_testkit::crash;
use adtb_testkit::entropy;
use adtb_testkit::seeds;

use adtb_testkit::profile::every_case;
use crash::{Reopen, Rounds, crash_loop};
use entropy::below;
use harness::{PAGE, finished, options};
use seeds::{share, sweep};

const OWNER: u32 = 41;
const SCAN: usize = 24;

const SWITCH_RATE: f64 = 0.01;
const CRASH_SWITCH_RATE: f64 = 0.3;

fn switching() -> Config {
    Config {
        switch_rate: SWITCH_RATE,
        ..Config::default()
    }
}

/// Returns the entry of key `id`: its big-endian bytes, so entries order as
/// keys do, padded to a length that varies by key.
fn entry(id: u32) -> Vec<u8> {
    let mut e = id.to_be_bytes().to_vec();
    e.resize(4 + (id as usize * 37) % 600, id as u8);
    e
}

fn id_of(entry: &[u8]) -> u32 {
    u32::from_be_bytes(entry[..4].try_into().unwrap())
}

/// Returns whether `tree` holds `entry`.
fn holds(pager: &Pager<SimRuntime>, tree: &BTree, entry: &[u8]) -> bool {
    let (lo, hi) = (Bound::Included(entry), Bound::Included(entry));
    !tree.range(lo, hi).collect(pager).expect("scan").is_empty()
}

/// Finish every split of `tree` whose page lacks its downlink, holding nothing. Returns how many.
fn repair(pager: &Pager<SimRuntime>, tree: &BTree) -> Result<usize, Error> {
    let finished = tree.repair_with(pager, || (), || true)?;
    Ok(finished.expect("nothing stops the pass"))
}

/// How the entries of a run are built from key ids.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Shape {
    /// Whole, as [`entry`] builds them.
    Whole,
    /// Sixteen ids to a four-byte key, each a remainder of that key, so that
    /// leaves keep postings.
    Grouped,
    /// A long prefix shared by every key, then the id, so that separators are long and the
    /// tree grows inner levels over few keys.
    Long,
}

impl Shape {
    fn encode(self, id: u32) -> Vec<u8> {
        match self {
            Shape::Whole => entry(id),
            Shape::Grouped => {
                let mut e = (id / 16).to_be_bytes().to_vec();
                e.extend_from_slice(&id.to_be_bytes());
                e.resize(44, id as u8);
                e
            }
            Shape::Long => {
                let mut e = vec![7; 300];
                e.extend_from_slice(&id.to_be_bytes());
                e
            }
        }
    }

    fn decode(self, e: &[u8]) -> u32 {
        match self {
            Shape::Whole => id_of(e),
            Shape::Grouped => u32::from_be_bytes(e[4..8].try_into().unwrap()),
            Shape::Long => u32::from_be_bytes(e[300..].try_into().unwrap()),
        }
    }
}

impl Entries for Shape {
    fn dead(&mut self, _: &[u8]) -> bool {
        false
    }

    fn key_len(&self, _: &[u8]) -> Option<usize> {
        match self {
            Shape::Whole | Shape::Long => None,
            Shape::Grouped => Some(4),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    Insert,
    Delete,
    Contains,
}

/// One operation on one key: what it did, what it returned, and the ticks of
/// its call and its return.
#[derive(Clone, Copy, Debug)]
struct Event {
    kind: Kind,
    result: bool,
    call: u64,
    ret: u64,
}

/// What the threads record, shared among them.
#[derive(Default)]
struct History {
    tick: AtomicU64,
    events: Mutex<BTreeMap<u32, Vec<Event>>>,
}

impl History {
    fn now(&self) -> u64 {
        self.tick.fetch_add(1, Relaxed)
    }

    fn record(&self, id: u32, kind: Kind, result: bool, call: u64, ret: u64) {
        let event = Event {
            kind,
            result,
            call,
            ret,
        };
        self.events
            .lock()
            .unwrap()
            .entry(id)
            .or_default()
            .push(event);
    }
}

/// Returns whether the events on one key have a serial order, consistent with
/// their calls and returns, in which each returns what a set would.
fn linearizable(events: &[Event]) -> bool {
    fn search(
        events: &[Event],
        done: &mut Vec<bool>,
        present: bool,
        seen: &mut HashSet<(Vec<bool>, bool)>,
    ) -> bool {
        if done.iter().all(|&d| d) {
            return true;
        }
        if !seen.insert((done.clone(), present)) {
            return false;
        }
        let deadline = (0..events.len())
            .filter(|&i| !done[i])
            .map(|i| events[i].ret)
            .min()
            .unwrap();
        for i in 0..events.len() {
            let e = events[i];
            if done[i] || e.call > deadline {
                continue;
            }
            let next = match e.kind {
                Kind::Insert if e.result != present => true,
                Kind::Delete if e.result == present => false,
                Kind::Contains if e.result == present => present,
                _ => continue,
            };
            done[i] = true;
            if search(events, done, next, seen) {
                return true;
            }
            done[i] = false;
        }
        false
    }
    search(
        events,
        &mut vec![false; events.len()],
        false,
        &mut HashSet::new(),
    )
}

/// Delete the entries `doomed` holds of from `tree`, in one pass. Returns each entry the pass met
/// and deleted, in the order it met them.
fn remove(pager: &Pager<SimRuntime>, tree: &BTree, doomed: impl Fn(&[u8]) -> bool) -> Vec<Vec<u8>> {
    let mut met = Vec::new();
    let keep = |e: &[u8]| {
        let doomed = doomed(e);
        if doomed {
            met.push(e.to_vec());
        }
        !doomed
    };
    let walk = tree.retain(pager, keep, &mut || true).expect("retain");
    assert_eq!(walk, Walk::Done(met.len()));
    met
}

/// How a worker picks the keys it changes.
#[derive(Clone, Copy, Debug)]
enum Keys {
    /// One key at a time, most of them among the first `hot`.
    Hot(u32),
    /// The runs of this many consecutive keys, inserted or deleted together, so
    /// that leaves fill and empty.
    Runs(u32),
}

impl Keys {
    /// Returns the ids of one change among `keys`.
    fn draw(self, rt: &SimRuntime, keys: u32) -> Range<u32> {
        let (first, n) = match self {
            Keys::Hot(hot) if rt.next_u64().is_multiple_of(2) => (below(rt, hot as usize), 1),
            Keys::Hot(_) => (below(rt, keys as usize), 1),
            Keys::Runs(n) => (below(rt, (keys / n) as usize) * n as usize, n),
        };
        first as u32..first as u32 + n
    }

    /// Returns how many changes one deleting pass makes.
    fn in_a_pass(self) -> usize {
        match self {
            Keys::Hot(_) => 48,
            Keys::Runs(_) => 8,
        }
    }
}

/// What each worker of a run does.
#[derive(Clone, Copy, Debug)]
struct Work {
    keys: u32,
    how: Keys,
    shape: Shape,
    steps: usize,
}

/// Run random inserts and reads over the keys of `work`, recording each in `history`.
fn worker(rt: &SimRuntime, pager: &Pager<SimRuntime>, tree: BTree, history: &History, work: Work) {
    let Work {
        keys,
        how,
        mut shape,
        steps,
    } = work;
    for _ in 0..steps {
        let run = how.draw(rt, keys);
        let id = run.start;
        let e = shape.encode(id);
        let call = history.now();
        match below(rt, 10) {
            0..=6 => {
                for k in run {
                    let call = history.now();
                    let r = tree
                        .insert_with(pager, &shape.encode(k), &mut shape)
                        .expect("insert");
                    history.record(k, Kind::Insert, r, call, history.now());
                }
            }
            7 => {
                let r = holds(pager, &tree, &e);
                history.record(id, Kind::Contains, r, call, history.now());
            }
            _ => {
                let mut cursor = tree.range(Bound::Included(&e), Bound::Unbounded);
                let mut found = BTreeSet::new();
                let mut last = keys - 1;
                while let Some(x) = cursor.next(pager).expect("scan") {
                    found.insert(shape.decode(&x));
                    if found.len() == SCAN {
                        last = shape.decode(&x);
                        break;
                    }
                }
                let ret = history.now();
                for k in id..=last {
                    history.record(k, Kind::Contains, found.contains(&k), call, ret);
                }
            }
        }
    }
}

/// Delete random keys of `work` pass by pass until no worker is `left`, recording in `history`
/// each entry a pass deletes.
fn remover(
    rt: &SimRuntime,
    pager: &Pager<SimRuntime>,
    tree: BTree,
    history: &History,
    work: Work,
    left: &AtomicUsize,
) {
    while left.load(Relaxed) > 0 {
        let doomed: BTreeSet<u32> = (0..work.how.in_a_pass())
            .flat_map(|_| work.how.draw(rt, work.keys))
            .collect();
        let call = history.now();
        let met = remove(pager, &tree, |e| doomed.contains(&work.shape.decode(e)));
        let ret = history.now();
        for e in met {
            history.record(work.shape.decode(&e), Kind::Delete, true, call, ret);
        }
    }
}

/// Run `threads` threads over one tree, one deleting and the others inserting and reading, and
/// check every key's history, then the tree's structure and contents, and that every page
/// allocated is a page of the tree. Returns the events recorded and the pairs of events on
/// one key that overlapped in time.
fn concurrent_run(
    seed: u64,
    threads: usize,
    steps: usize,
    pool: usize,
    how: Keys,
    shape: Shape,
) -> (usize, usize) {
    let mut sim = Sim::new(seed, switching());
    let history = Arc::new(History::default());
    let h = history.clone();
    let keys = 1500;
    finished(&mut sim, move |rt| {
        let pager = Pager::create(rt.clone(), &options(pool)).expect("create");
        let tree = BTree::create(&pager, OWNER).expect("create tree");
        let work = Work {
            keys,
            how,
            shape,
            steps,
        };
        let left = Arc::new(AtomicUsize::new(threads - 1));
        let mut workers: Vec<_> = (1..threads)
            .map(|i| {
                let (pager, rt2, h, left) = (pager.clone(), rt.clone(), h.clone(), left.clone());
                rt.spawn(&format!("worker {i}"), move || {
                    worker(&rt2, &pager, tree, &h, work);
                    left.fetch_sub(1, Relaxed);
                })
            })
            .collect();
        let (p, rt2, h2) = (pager.clone(), rt.clone(), h.clone());
        workers.push(rt.spawn("remover", move || {
            remover(&rt2, &p, tree, &h2, work, &left);
        }));
        for w in workers {
            rt.join(w);
        }
        let entries = tree.verify(&pager).expect("verify");
        assert_eq!(repair(&pager, &tree), Ok(0));
        let call = h.now();
        let present: BTreeSet<u32> = entries.iter().map(|e| shape.decode(e)).collect();
        for id in 0..keys {
            h.record(id, Kind::Contains, present.contains(&id), call, call);
        }
        assert!(tree.height(&pager).unwrap() >= 1);
        let pages: BTreeSet<Pid> = tree.pages(&pager).unwrap().into_iter().collect();
        let allocated: BTreeSet<Pid> = pager.allocated().unwrap().into_iter().collect();
        assert_eq!(
            allocated, pages,
            "seed {seed}: pages allocated outside the tree"
        );
    });
    let events = history.events.lock().unwrap();
    let mut total = 0;
    let mut overlaps = 0;
    for (id, evs) in events.iter() {
        assert!(
            linearizable(evs),
            "seed {seed}: no serial order explains key {id}: {evs:?}"
        );
        total += evs.len();
        for (i, a) in evs.iter().enumerate() {
            overlaps += evs[i + 1..]
                .iter()
                .filter(|b| a.call < b.ret && b.call < a.ret)
                .count();
        }
    }
    (total, overlaps)
}

#[test]
fn concurrent_operations_are_linearizable_by_key() {
    const SEEDS: Range<u64> = 0..3;
    let mut overlaps = 0;
    for seed in sweep(SEEDS) {
        overlaps += concurrent_run(seed, 6, 500, 32, Keys::Hot(48), Shape::Whole).1;
    }
    concurrent_run(7, 4, 600, 512, Keys::Hot(48), Shape::Whole);
    assert!(
        overlaps >= share(SEEDS, 100),
        "only {overlaps} overlapping pairs"
    );
}

#[test]
fn leaves_emptied_and_refilled_by_many_threads_stay_linearizable_by_key() {
    const SEEDS: Range<u64> = 0..3;
    let mut overlaps = 0;
    for seed in sweep(SEEDS) {
        overlaps += concurrent_run(seed, 5, 120, 32, Keys::Runs(16), Shape::Whole).1;
    }
    assert!(
        overlaps >= share(SEEDS, 100),
        "only {overlaps} overlapping pairs"
    );
}

#[test]
fn inner_pages_dissolved_by_many_threads_stay_linearizable_by_key() {
    const SEEDS: Range<u64> = 0..3;
    let (mut overlaps, mut dissolved) = (0, 0);
    for seed in sweep(SEEDS) {
        let before = super::super::unlink::UNLINKED[super::super::unlink::DISSOLVED].load(Relaxed);
        overlaps += concurrent_run(seed, 5, 40, 32, Keys::Runs(64), Shape::Long).1;
        dissolved +=
            super::super::unlink::UNLINKED[super::super::unlink::DISSOLVED].load(Relaxed) - before;
    }
    assert!(
        dissolved >= share(SEEDS, 12),
        "only {dissolved} pages dissolved"
    );
    assert!(
        overlaps >= share(SEEDS, 100),
        "only {overlaps} overlapping pairs"
    );
}

#[test]
fn postings_changed_by_many_threads_stay_linearizable_by_entry() {
    const SEEDS: Range<u64> = 0..3;
    let mut overlaps = 0;
    for seed in sweep(SEEDS) {
        overlaps += concurrent_run(seed, 5, 120, 32, Keys::Runs(16), Shape::Grouped).1;
        overlaps += concurrent_run(seed + 10, 5, 400, 32, Keys::Hot(48), Shape::Grouped).1;
    }
    assert!(
        overlaps >= share(SEEDS, 100),
        "only {overlaps} overlapping pairs"
    );
}

#[test]
fn the_checker_refuses_a_history_no_serial_order_explains() {
    let e = |kind, result, call, ret| Event {
        kind,
        result,
        call,
        ret,
    };
    let ok = [
        e(Kind::Insert, true, 0, 5),
        e(Kind::Contains, false, 1, 2),
        e(Kind::Contains, true, 3, 4),
    ];
    assert!(linearizable(&ok));
    let stale = [e(Kind::Insert, true, 0, 1), e(Kind::Contains, false, 2, 3)];
    assert!(!linearizable(&stale));
    let twice = [e(Kind::Insert, true, 0, 3), e(Kind::Insert, true, 1, 2)];
    assert!(!linearizable(&twice));
}

/// What the clients know, kept outside the simulated process so it survives
/// crashes. Each thread owns the keys whose top byte is its number.
#[derive(Default)]
struct World {
    root: Option<Pid>,
    /// Each thread's operations begun, an insert when true, in order.
    ops: Vec<Vec<(bool, u32)>>,
    /// Every operation of a thread before this one is durable.
    durable: Vec<usize>,
    /// The recorded events before and after each insert of the last run.
    spans: Vec<(usize, usize)>,
    /// Each thread's operations made durable in the last run, after how many recorded events.
    forced: Vec<Vec<(usize, usize)>>,
    /// The runs begun; the threads take turns at being the one that deletes in a run.
    runs: usize,
}

const THREADS: usize = 4;
/// The changes each thread makes in a run of the crash search.
const STEPS: usize = 28;
/// The runs of 16 keys of its own that a thread that only inserts draws from in one run of the
/// crash search, none of them drawn from before.
const FRESH: usize = 10;
const SEEK: usize = 32;

fn crash_worker(
    rt: &SimRuntime,
    pager: &Pager<SimRuntime>,
    world: &Mutex<World>,
    t: usize,
    round: usize,
    mut shape: Shape,
) {
    let deletes = t == round % THREADS;
    let tree = BTree::open(world.lock().unwrap().root.unwrap(), OWNER);
    for _ in 0..STEPS {
        let run = if deletes {
            below(rt, FRESH * (round + 1))
        } else {
            FRESH * round + below(rt, FRESH)
        };
        let first = ((t as u32) << 24) | (run as u32 * 16);
        if !deletes || below(rt, 6) > 0 {
            for id in first..first + 16 {
                world.lock().unwrap().ops[t].push((true, id));
                let start = rt.recorded();
                let e = shape.encode(id);
                tree.insert_with(pager, &e, &mut shape).expect("insert");
                world.lock().unwrap().spans.push((start, rt.recorded()));
            }
        } else {
            let run = first..first + 256;
            let begun = run.clone().map(|id| (false, id));
            world.lock().unwrap().ops[t].extend(begun);
            remove(pager, &tree, |e| run.contains(&shape.decode(e)));
        }
        match below(rt, 30) {
            0..=2 => {
                pager.flush_log();
                let after = rt.recorded();
                let mut w = world.lock().unwrap();
                let len = w.ops[t].len();
                w.durable[t] = len;
                w.forced[t].push((after, len));
            }
            3 => {
                pager.flush_pages(1 + below(rt, 4));
            }
            4 => pager.checkpoint(),
            _ => {}
        }
    }
}

fn crash_run(rt: SimRuntime, world: &Arc<Mutex<World>>, shape: Shape) {
    let (pager, _) = Pager::open(rt.clone(), &options(24)).expect("open");
    let round = {
        let mut w = world.lock().unwrap();
        w.runs += 1;
        w.runs - 1
    };
    let workers: Vec<_> = (0..THREADS)
        .map(|t| {
            let (pager, rt2, w) = (pager.clone(), rt.clone(), world.clone());
            rt.spawn(&format!("worker {t}"), move || {
                crash_worker(&rt2, &pager, &w, t, round, shape);
            })
        })
        .collect();
    let done = Arc::new(AtomicBool::new(false));
    let (p, stop, r) = (pager, done.clone(), rt.clone());
    let flusher = rt.spawn("flusher", move || {
        while !stop.load(Relaxed) {
            p.flush_log();
            r.yield_now();
        }
    });
    for w in workers {
        rt.join(w);
    }
    done.store(true, Relaxed);
    rt.join(flusher);
}

/// Returns the length of the prefix of `ops`, at least `from` long, after
/// which a set holds exactly `found`.
fn matching_prefix(ops: &[(bool, u32)], from: usize, found: &BTreeSet<u32>) -> Option<usize> {
    let mut model = BTreeSet::new();
    for &(insert, id) in &ops[..from] {
        if insert {
            model.insert(id);
        } else {
            model.remove(&id);
        }
    }
    for k in from..=ops.len() {
        if &model == found {
            return Some(k);
        }
        if let Some(&(insert, id)) = ops.get(k) {
            if insert {
                model.insert(id);
            } else {
                model.remove(&id);
            }
        }
    }
    None
}

fn crash_config() -> Config {
    Config {
        faults: Faults {
            torn_p: 0.5,
            ..Faults::none(512)
        },
        switch_rate: CRASH_SWITCH_RATE,
        ..Config::default()
    }
}

/// Returns the number of splits incomplete in the forced state after the
/// first `at` events of `recording`.
fn incomplete_at(recording: &Recording, at: usize, root: Pid, seed: u64) -> usize {
    let files = recording.images(at, 1, seed).swap_remove(0);
    let mut sim = Sim::with_files(seed, Config::default(), files);
    let mut n = 0;
    finished(&mut sim, |rt| {
        let (pager, _) = Pager::open(rt, &options(24)).expect("reopen");
        n = repair(&pager, &BTree::open(root, OWNER)).expect("repair");
    });
    n
}

/// Run the threads to their end, recording them, and replace `sim` by the
/// forced state at a log force inside an insert that leaves a split
/// incomplete, sought among [`SEEK`] such forces spread back from the end of
/// the run, or at the last force inside an insert when none does.
fn crash_at_a_flush(sim: &mut Sim, world: &Arc<Mutex<World>>, seed: u64, shape: Shape) {
    let durable = {
        let mut w = world.lock().unwrap();
        w.spans.clear();
        w.forced.iter_mut().for_each(Vec::clear);
        w.durable.clone()
    };
    sim.record();
    let w = world.clone();
    finished(sim, move |rt| crash_run(rt, &w, shape));
    let recording = sim.recording();
    let flushes = recording.flushes();
    let mut w = world.lock().unwrap();
    let root = w.root.unwrap();
    let inside: Vec<usize> = flushes
        .iter()
        .rev()
        .copied()
        .filter(|&f| w.spans.iter().any(|&(s, e)| s < f && f < e))
        .collect();
    let at = inside
        .iter()
        .step_by(inside.len().div_ceil(SEEK).max(1))
        .find(|&&f| incomplete_at(&recording, f, root, seed) > 0)
        .or(inside.first())
        .or(flushes.last())
        .copied()
        .expect("the threads force the log");
    let files = recording.images(at, 1, seed).swap_remove(0);
    *sim = Sim::with_files(seed, crash_config(), files);
    w.durable = w
        .forced
        .iter()
        .zip(durable)
        .map(|(marks, before)| {
            marks
                .iter()
                .rev()
                .find(|&&(after, _)| after <= at)
                .map_or(before, |&(_, len)| len)
        })
        .collect();
}

/// Returns the rounds that crashed of `rounds` runs crashed at a time, and
/// the rounds whose crash left a split for repair to finish, of those and of
/// `cuts` runs cut at a log force inside an insert.
#[must_use]
fn threaded_crash_rounds(seed: u64, rounds: usize, cuts: usize, shape: Shape) -> (usize, usize) {
    let mut sim = Sim::new(seed, crash_config());
    let world = Arc::new(Mutex::new(World {
        ops: vec![Vec::new(); THREADS],
        durable: vec![0; THREADS],
        forced: vec![Vec::new(); THREADS],
        ..World::default()
    }));
    let w = world.clone();
    finished(&mut sim, move |rt| {
        let pager = Pager::create(rt, &options(24)).expect("create");
        let tree = BTree::create(&pager, OWNER).expect("create tree");
        pager.flush_log();
        w.lock().unwrap().root = Some(tree.root());
    });
    let mut repaired = 0;
    let out = crash_loop(
        &mut sim,
        seed,
        crash_config().faults,
        Rounds::new(rounds + cuts, 2_000, 150_000),
        &mut |r| {
            let round = r.index();
            if round % 2 == 1 && round < 2 * cuts {
                let sim = r.sim();
                sim.set_faults(crash_config().faults);
                crash_at_a_flush(sim, &world, seed * 1000 + round as u64, shape);
            } else {
                let w = world.clone();
                r.crash(Box::new(move |rt| crash_run(rt, &w, shape)));
            }
        },
        &mut |rt, _| restarted(rt, &world, shape, &mut repaired),
    );
    (out.crashed(), repaired)
}

/// Returns what checking the tree `world` holds in a reopened file finds wrong, counting in
/// `repaired` a reopen that finished a split. The tree must verify, repair once and then not
/// again, own every allocated page, and hold for each thread the entries of a prefix of its
/// operations at least as long as the durable one, to which the thread's operations are then cut.
fn restarted(rt: SimRuntime, world: &Mutex<World>, shape: Shape, repaired: &mut usize) -> Reopen {
    let root = world.lock().unwrap().root.unwrap();
    let (pager, _) = Pager::open(rt, &options(24)).expect("reopen");
    let tree = BTree::open(root, OWNER);
    let entries = match tree.verify(&pager) {
        Ok(entries) => entries,
        Err(e) => {
            return Reopen::found(vec![format!("the tree fails its check: {e:?}")]);
        }
    };
    let mut problems = Vec::new();
    *repaired += usize::from(repair(&pager, &tree).expect("repair") > 0);
    let again = repair(&pager, &tree);
    if again != Ok(0) {
        problems.push(format!("a second repair answers {again:?}"));
    }
    if tree.verify(&pager).as_ref() != Ok(&entries) {
        problems.push("the repaired tree holds other entries".into());
    }
    let pages: BTreeSet<Pid> = tree.pages(&pager).unwrap().into_iter().collect();
    let allocated: BTreeSet<Pid> = pager.allocated().unwrap().into_iter().collect();
    if allocated != pages {
        problems.push(format!(
            "pages leaked: allocated {allocated:?}, the tree's {pages:?}"
        ));
    }
    pager.flush_log();
    let ids: Vec<u32> = entries.iter().map(|e| shape.decode(e)).collect();
    let mut w = world.lock().unwrap();
    for t in 0..THREADS {
        let mine: BTreeSet<u32> = ids
            .iter()
            .copied()
            .filter(|id| (id >> 24) as usize == t)
            .collect();
        match matching_prefix(&w.ops[t], w.durable[t], &mine) {
            Some(kept) => {
                w.ops[t].truncate(kept);
                w.durable[t] = kept;
            }
            None => problems.push(format!(
                "thread {t}: {} entries match no prefix of {} operations from {}",
                mine.len(),
                w.ops[t].len(),
                w.durable[t]
            )),
        }
    }
    Reopen::found(problems)
}

/// Run seeds 0 to 2, one of each shape, the long entries dissolving pages above the leaves
/// between crashes; the profile `deep` sweeps seeds 0..6 at its size.
#[test]
fn threads_crashed_together_recover_a_prefix_of_each_threads_operations() {
    use super::super::unlink::{DISSOLVED, UNLINKED};
    const SEEDS: Range<u64> = 0..3;
    let seeds = if every_case() { sweep(0..6) } else { SEEDS };
    let (mut crashes, mut repaired, mut dissolved) = (0, 0, 0);
    for seed in seeds {
        let shape = [Shape::Whole, Shape::Grouped, Shape::Long][seed as usize % 3];
        let before = UNLINKED[DISSOLVED].load(Relaxed);
        let (c, r) = threaded_crash_rounds(seed, 5, 2, shape);
        crashes += c;
        repaired += r;
        if shape == Shape::Long {
            dissolved += UNLINKED[DISSOLVED].load(Relaxed) - before;
        }
    }
    eprintln!("{crashes} crashes, {repaired} left a split to finish, {dissolved} dissolved");
    assert!(crashes >= share(SEEDS, 5), "only {crashes} crashes");
    assert!(
        repaired >= share(SEEDS, 2),
        "only {repaired} crashes left a split incomplete"
    );
    assert!(
        dissolved >= 1,
        "no page above the leaves dissolved in a crash round"
    );
}

/// Fill a tree with the even keys below `2 * n`, then run `retain` dropping
/// the even multiples of three beside threads inserting the odd keys, which
/// split the leaves the walk passes.
fn retain_beside_inserts(seed: u64, n: u32, inserters: u32) {
    let mut sim = Sim::new(seed, switching());
    finished(&mut sim, move |rt| {
        let pager = Pager::create(rt.clone(), &options(32)).expect("create");
        let tree = BTree::create(&pager, OWNER).expect("create tree");
        for k in 0..n {
            assert_eq!(tree.insert(&pager, &entry(2 * k)), Ok(true));
        }
        let dropped = |id: u32| id.is_multiple_of(2) && id.is_multiple_of(3);
        let inserted = Arc::new(AtomicU64::new(0));
        let mut threads: Vec<_> = (0..inserters)
            .map(|t| {
                let (pager, rt2, inserted) = (pager.clone(), rt.clone(), inserted.clone());
                rt.spawn(&format!("inserter {t}"), move || {
                    for k in (t..n).step_by(inserters as usize) {
                        let id = 2 * k + 1;
                        assert_eq!(tree.insert(&pager, &entry(id)), Ok(true));
                        inserted.fetch_add(1, Relaxed);
                        if below(&rt2, 4) == 0 {
                            rt2.yield_now();
                        }
                    }
                })
            })
            .collect();
        let deleted = Arc::new(Mutex::new((0, 0)));
        let (p, d, i) = (pager.clone(), deleted.clone(), inserted);
        threads.push(rt.spawn("retain", move || {
            let before = i.load(Relaxed);
            let walk = tree.retain(&p, |e| !dropped(id_of(e)), &mut || true);
            let Ok(Walk::Done(n)) = walk else {
                panic!("nothing stops the pass: {walk:?}")
            };
            *d.lock().unwrap() = (n, i.load(Relaxed) - before);
        }));
        for t in threads {
            rt.join(t);
        }
        let expected: Vec<Vec<u8>> = (0..2 * n).filter(|&id| !dropped(id)).map(entry).collect();
        assert_eq!(tree.verify(&pager).as_ref(), Ok(&expected), "seed {seed}");
        assert_eq!(repair(&pager, &tree), Ok(0));
        let (deleted, during) = *deleted.lock().unwrap();
        assert_eq!(deleted, (0..n).filter(|k| dropped(2 * k)).count());
        assert!(during > 0, "seed {seed}: no insert ran during the walk");
    });
}

#[test]
fn retain_beside_concurrent_inserts_judges_every_entry_present_before_it() {
    for seed in 0..4 {
        retain_beside_inserts(seed, 600, 3);
    }
}

/// Returns the number of leaves among the tree's pages.
fn leaves(pager: &Pager<SimRuntime>, tree: &BTree) -> usize {
    tree.pages(pager)
        .unwrap()
        .into_iter()
        .filter(|&p| kind(&pager.read(p).unwrap()) == PageKind::IndexLeaf as u16)
        .count()
}

fn with_tree(seed: u64, body: impl FnOnce(&Pager<SimRuntime>, BTree) + Send) {
    let mut sim = Sim::new(seed, Config::default());
    finished(&mut sim, |rt| {
        let pager = Pager::create(rt, &options(64)).expect("create");
        let tree = BTree::create(&pager, OWNER).expect("create tree");
        body(&pager, tree);
    });
}

fn allocated(pager: &Pager<SimRuntime>) -> BTreeSet<Pid> {
    pager.allocated().unwrap().into_iter().collect()
}

#[test]
fn ascending_inserts_fill_the_leaves_they_leave_behind() {
    with_tree(30, |pager, tree| {
        let n = 3000;
        for id in 0..n {
            assert_eq!(tree.insert(pager, &entry(id)), Ok(true));
        }
        let bytes: usize = (0..n).map(|id| entry(id).len() + 4).sum();
        let full = bytes.div_ceil(PAGE - 64);
        let got = leaves(pager, &tree);
        assert!(got * 10 <= full * 12, "{got} leaves hold what {full} could");
        let all: Vec<Vec<u8>> = (0..n).map(entry).collect();
        assert_eq!(tree.verify(pager), Ok(all));
    });
}

#[test]
fn emptied_leaves_are_unlinked_freed_and_reused() {
    with_tree(31, |pager, tree| {
        let n = 3000;
        for id in (0..n).rev() {
            assert_eq!(tree.insert(pager, &entry(id)), Ok(true));
        }
        let before = allocated(pager);
        for first in (0..n).step_by(250) {
            let run = first..first + 250;
            let met = remove(pager, &tree, |e| run.contains(&id_of(e)));
            assert_eq!(met, run.map(entry).collect::<Vec<_>>());
        }
        assert_eq!(tree.verify(pager), Ok(Vec::new()));
        let pages: BTreeSet<Pid> = tree.pages(pager).unwrap().into_iter().collect();
        assert_eq!(allocated(pager), pages);
        let height = usize::from(tree.height(pager).unwrap());
        assert!(
            pages.len() <= height + 1,
            "{} pages at height {height}",
            pages.len()
        );
        for id in (0..n).rev() {
            assert_eq!(tree.insert(pager, &entry(id)), Ok(true));
        }
        let after = allocated(pager);
        let fresh = after.difference(&before).count();
        assert!(
            fresh <= 2,
            "{fresh} of {} pages were never freed ones",
            after.len()
        );
        assert_eq!(tree.verify(pager).unwrap().len(), n as usize);
    });
}

#[test]
fn retain_unlinks_the_leaves_it_empties() {
    with_tree(32, |pager, tree| {
        let n = 2000;
        for id in 0..n {
            assert_eq!(tree.insert(pager, &entry(id)), Ok(true));
        }
        let full = leaves(pager, &tree);
        let dropped = |id: u32| (200..1800).contains(&id);
        let deleted = tree
            .retain(pager, |e| !dropped(id_of(e)), &mut || true)
            .unwrap();
        assert_eq!(deleted, Walk::Done(1600));
        let kept: Vec<Vec<u8>> = (0..n).filter(|&id| !dropped(id)).map(entry).collect();
        assert_eq!(tree.verify(pager), Ok(kept));
        let pages: BTreeSet<Pid> = tree.pages(pager).unwrap().into_iter().collect();
        assert_eq!(allocated(pager), pages);
        assert!(
            leaves(pager, &tree) * 3 < full,
            "{} of {full} leaves left",
            leaves(pager, &tree)
        );
    });
}

/// Entries kept whole, judged dead by a closure.
struct Dead<F>(F);

impl<F: FnMut(&[u8]) -> bool> Entries for Dead<F> {
    fn dead(&mut self, entry: &[u8]) -> bool {
        (self.0)(entry)
    }

    fn key_len(&self, _: &[u8]) -> Option<usize> {
        None
    }
}

#[test]
fn an_insert_into_a_full_leaf_deletes_dead_entries_before_splitting() {
    with_tree(33, |pager, tree| {
        let fixed = |id: u32, tail: u8| {
            let mut e = id.to_be_bytes().to_vec();
            e.resize(200, tail);
            e
        };
        let mut id = 0;
        while leaves(pager, &tree) == 1 {
            tree.insert(pager, &fixed(id, 0)).unwrap();
            id += 1;
        }
        let pages = tree.pages(pager).unwrap().len();
        let dead = |e: &[u8]| e[199] == 0 && id_of(e).is_multiple_of(2);
        for k in 0..5 {
            let e = fixed(2 * k + 1, 1);
            assert_eq!(tree.insert_with(pager, &e, &mut Dead(dead)), Ok(true));
        }
        assert_eq!(tree.pages(pager).unwrap().len(), pages);
        let left = tree.verify(pager).unwrap();
        let expected: Vec<Vec<u8>> = (0..id)
            .flat_map(|i| [fixed(i, 0), fixed(i, 1)])
            .filter(|e| left.contains(e))
            .collect();
        assert_eq!(left, expected);
        assert!(!left.contains(&fixed(0, 0)));
        assert!(left.contains(&fixed(1, 0)));
        for k in 0..5 {
            assert!(holds(pager, &tree, &fixed(2 * k + 1, 1)));
        }
    });
}

/// Returns the pages of `tree` and how many of its leaves hold an entry.
fn held(pager: &Pager<SimRuntime>, tree: &BTree) -> (usize, usize) {
    let pages = tree.pages(pager).unwrap();
    let full = pages
        .iter()
        .map(|&p| pager.read(p).unwrap())
        .filter(|page| {
            let leaf = kind(page) == PageKind::IndexLeaf as u16;
            leaf && node::Node::new(page).unwrap().count() > 0
        })
        .count();
    (pages.len(), full)
}

/// One change of a churned tree.
enum Churn {
    Insert(u32),
    Remove(BTreeSet<u32>),
}

/// A tree whose key range churns holds pages bounded by its live entries, not by the entries it
/// ever held: at most one page per level of the tree for each leaf holding an entry and one
/// more. Space: n and 2n keys inserted ascending, descending and in a fixed scattered order, each
/// deleted, forty in a pass, once 40 to 79 later keys are in, and n and 2n keys inserted ascending
/// then deleted in the scattered order, 800 in a pass, down to 40; every way an unlink takes is reached.
#[test]
fn a_churned_tree_holds_pages_bounded_by_its_live_leaves() {
    use super::super::unlink::{ABOVE_ONE, ACROSS_PARENTS, ONTO_LEFT, UNLINKED};
    let long = |id: u32| {
        let mut e = vec![7; 600];
        e.extend_from_slice(&id.to_be_bytes());
        e
    };
    let long_id = |e: &[u8]| u32::from_be_bytes(e[600..].try_into().unwrap());
    let (window, pass) = (40, 40);
    let kinds = [ONTO_LEFT, ACROSS_PARENTS, ABOVE_ONE];
    let counted = || kinds.map(|k| UNLINKED[k].load(Relaxed));
    let before = counted();
    for n in [3000_u32, 6000] {
        let scattered: Vec<u32> = (0..n).map(|i| i * 7919 % n).collect();
        let churn = |ids: Vec<u32>| -> Vec<Churn> {
            let mut ops = Vec::new();
            for (i, &id) in ids.iter().enumerate() {
                ops.push(Churn::Insert(id));
                let due = (i + 1).saturating_sub(window);
                if due > 0 && due.is_multiple_of(pass) {
                    ops.push(Churn::Remove(
                        ids[due - pass..due].iter().copied().collect(),
                    ));
                }
            }
            ops
        };
        let drain = (0..n).map(Churn::Insert).chain(
            scattered[..n as usize - window]
                .chunks(800)
                .map(|ids| Churn::Remove(ids.iter().copied().collect())),
        );
        let cases = [
            churn((0..n).collect()),
            churn((0..n).rev().collect()),
            churn(scattered.clone()),
            drain.collect(),
        ];
        for (o, ops) in cases.iter().enumerate() {
            with_tree(36, |pager, tree| {
                let mut live = BTreeSet::new();
                for op in ops {
                    match op {
                        Churn::Insert(id) => {
                            live.insert(*id);
                            assert_eq!(tree.insert(pager, &long(*id)), Ok(true), "n {n} case {o}");
                        }
                        Churn::Remove(ids) => {
                            live.retain(|id| !ids.contains(id));
                            let met = remove(pager, &tree, |e| ids.contains(&long_id(e)));
                            let all: Vec<_> = ids.iter().copied().map(long).collect();
                            assert_eq!(met, all, "n {n} case {o}");
                        }
                    }
                }
                let live = live.into_iter().map(long).collect();
                assert_eq!(tree.verify(pager), Ok(live), "n {n} case {o}");
                let pages: BTreeSet<Pid> = tree.pages(pager).unwrap().into_iter().collect();
                assert_eq!(allocated(pager), pages, "n {n} case {o}");
                let height = usize::from(tree.height(pager).unwrap());
                let (held, full) = held(pager, &tree);
                assert!(height >= 2, "n {n} case {o}: height {height}");
                let bound = (height + 1) * (full + 1);
                assert!(
                    held <= bound,
                    "n {n} case {o}: {held} pages over {full} full leaves at height {height}"
                );
            });
        }
    }
    let reached: Vec<usize> = counted().iter().zip(before).map(|(a, b)| a - b).collect();
    assert!(
        reached.iter().all(|&k| k >= 1),
        "unlinks onto the left, across parents and above one level: {reached:?}"
    );
}

/// Run `body` as the one process of a simulation that switches threads often inside page memory.
fn stressed(seed: u64, body: impl FnOnce(SimRuntime)) {
    let config = Config {
        switch_rate: 0.3,
        ..Config::default()
    };
    let mut sim = Sim::new(seed, config);
    adtb_testkit::process::run(&mut sim, body);
}

/// Returns a pager and a tree of 300 keys in it.
fn checked_tree(rt: SimRuntime) -> (Pager<SimRuntime>, BTree) {
    let pager = Pager::create(rt, &options(32)).expect("create");
    let tree = BTree::create(&pager, 30).unwrap();
    for key in 0..300i64 {
        tree.insert(&pager, &key.to_be_bytes()).unwrap();
    }
    pager.flush_log();
    (pager, tree)
}

#[test]
fn a_live_tree_check_finds_nothing_while_writers_split_and_unlink_pages() {
    for seed in sweep(200..203) {
        stressed(seed, |rt| {
            let (pager, tree) = checked_tree(rt.clone());
            let stop = Arc::new(AtomicBool::new(false));
            let written: Arc<[AtomicU64; 3]> = Arc::default();
            let removed: Arc<[AtomicU64; 3]> = Arc::default();
            let mut workers: Vec<_> = (0..3)
                .map(|w| {
                    let (rt2, pager, stop) = (rt.clone(), pager.clone(), stop.clone());
                    let (written, removed) = (written.clone(), removed.clone());
                    rt.spawn(&format!("tree writer {w}"), move || {
                        while !stop.load(Relaxed) {
                            let n = written[w].load(Relaxed);
                            if removed[w].load(Relaxed) == n {
                                for i in 0..80 {
                                    let key = format!("{w:03}-{n:06}-{i:03}-{:0200}", 0);
                                    tree.insert(&pager, key.as_bytes()).unwrap();
                                }
                                written[w].store(n + 1, Relaxed);
                            }
                            rt2.yield_now();
                        }
                    })
                })
                .collect();
            let (rt2, p, stopped, gone) =
                (rt.clone(), pager.clone(), stop.clone(), removed.clone());
            workers.push(rt.spawn("tree remover", move || {
                while !stopped.load(Relaxed) {
                    let before = written.each_ref().map(|n| n.load(Relaxed));
                    let finished = |e: &[u8]| {
                        let key = std::str::from_utf8(e).ok().filter(|k| k.len() > 200);
                        key.is_some_and(|k| {
                            let (w, n) = (k[..3].parse::<usize>(), k[4..10].parse::<u64>());
                            n.unwrap() < before[w.unwrap()]
                        })
                    };
                    let left: u64 = (0..3).map(|w| before[w] - gone[w].load(Relaxed)).sum();
                    assert_eq!(remove(&p, &tree, finished).len() as u64, 80 * left);
                    for (gone, before) in gone.iter().zip(before) {
                        gone.store(before, Relaxed);
                    }
                    rt2.yield_now();
                }
            }));
            for round in 0..100 {
                let found = tree.check_live(&pager).unwrap();
                assert!(found.is_empty(), "seed {seed} round {round}: {found:?}");
            }
            let removed: u64 = removed.iter().map(|n| n.load(Relaxed)).sum();
            assert!(
                removed >= 3,
                "seed {seed}: {removed} batches deleted beside the checks"
            );
            stop.store(true, Relaxed);
            for t in workers {
                rt.join(t);
            }
        });
    }
}

#[test]
fn a_tree_check_out_of_retries_goes_on_past_the_changing_pair() {
    for seed in sweep(210..213) {
        stressed(seed, |rt| {
            let (pager, tree) = checked_tree(rt.clone());
            let key = |a: u64, b: u64| format!("{a:03}-{b:06}-{:0200}", 0);
            for b in 0..200 {
                tree.insert(&pager, key(5, b).as_bytes()).unwrap();
            }
            let leaf = *tree.pages(&pager).unwrap().last().unwrap();
            tree.misorder_leaf(&pager, leaf).unwrap();
            let stop = Arc::new(AtomicBool::new(false));
            let (rt2, hot, stopped) = (rt.clone(), pager.clone(), stop.clone());
            let writer = rt.spawn("hot", move || {
                let mut n = 0;
                while !stopped.load(Relaxed) {
                    let k = format!("001-{n:06}-{:0200}", 0);
                    tree.insert(&hot, k.as_bytes()).unwrap();
                    assert_eq!(remove(&hot, &tree, |e| e == k.as_bytes()).len(), 1);
                    n = (n + 1) % 40;
                    rt2.yield_now();
                }
            });
            for round in 0..20 {
                let found = tree.check_live_trying(&pager, 0).unwrap();
                assert!(
                    found.iter().any(|(p, _)| *p == leaf),
                    "seed {seed} round {round}: {found:?}"
                );
            }
            stop.store(true, Relaxed);
            rt.join(writer);
        });
    }
}

#[test]
fn a_live_check_reports_a_posting_out_of_order_as_entries_out_of_order_and_walks_on() {
    stressed(0, |rt| {
        let (pager, tree) = checked_tree(rt);
        for b in 0..100 {
            let k = format!("{b:06}-{:0200}", 0);
            tree.insert(&pager, k.as_bytes()).unwrap();
        }
        let leaves: Vec<Pid> = tree
            .pages(&pager)
            .unwrap()
            .into_iter()
            .filter(|&p| kind(&pager.read(p).unwrap()) == PageKind::IndexLeaf as u16)
            .collect();
        let (first, last) = (leaves[0], leaves[leaves.len() - 1]);
        assert_ne!(first, last, "the tree has two leaves");
        let high = {
            let page = pager.read(first).unwrap();
            let n = node_of(&page, tree.owner()).unwrap();
            node::fences(&n).unwrap()
        };
        let posting =
            Item::posting(vec![0; 7], vec![vec![0], vec![1]]).expect("an increasing posting");
        pager
            .update(&[first], |p| {
                node::build(p[0], 0, &[posting], high.bounds());
                let at = usize::from(u16::from_le_bytes([p[0][42], p[0][43]]));
                p[0].swap(at + 12, at + 14);
            })
            .unwrap();
        tree.misorder_leaf(&pager, last).unwrap();
        let out_of_order = "holds entries out of order".to_owned();
        assert_eq!(
            tree.check_live(&pager).unwrap(),
            vec![(first, out_of_order.clone()), (last, out_of_order)]
        );
    });
}
