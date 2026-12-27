use crate::test_world::crash_config;
use crate::test_world::history::key_schema;
use std::collections::{BTreeMap, BTreeSet};
use std::ops::{Bound, Range};
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering::Relaxed;
use std::sync::{Arc, Mutex};

use crate::key::{CtorId, Dir, Entry, KeySchema, KeyType, Scalar, Tid, Value};
use crate::runtime::{Entropy, OpKind, Runtime, Threads};
use crate::verify::Inventory;
use adtb_sim::{Config, Match, Recording, Sim, SimRuntime};
use adtb_store::btree::BuildError;
use adtb_store::btree::{BTree, Cursor, Error, Index, Rot};
use adtb_store::steps::{Judging, Step};
use adtb_store::storage::{Options, Pager, Pid, Walk};

use crate::test_world as harness;
use crate::test_world::recovery;
use adtb_testkit::crash;
use adtb_testkit::entropy;
use adtb_testkit::{profile, seeds};

use adtb_store::test_world::{PAGE, options};
use crash::{Reopen, Rounds, crash_loop};
use entropy::below;
use harness::finished;
use recovery::verify_after_crash;
use seeds::{assert_reached, share, sweep};

const FRAMES: usize = 64;

const OWNER: u32 = 41;
const SCAN: usize = 64;

/// Run `body` over a new database in a fresh simulation.
fn with_pager(seed: u64, body: impl FnOnce(&SimRuntime, &Pager<SimRuntime>)) {
    let mut sim = Sim::new(seed, Config::default());
    finished(&mut sim, |rt| {
        let pager = Pager::create(rt.clone(), &options(FRAMES)).expect("create");
        body(&rt, &pager);
    });
}

/// Returns an entry drawn from few bytes, so that entries share long prefixes.
fn gen_entry(rt: &SimRuntime, max_len: usize) -> Vec<u8> {
    let len = if rt.next_u64().is_multiple_of(50) {
        max_len - below(rt, 4)
    } else {
        below(rt, 300.min(max_len))
    };
    let alphabet = [0x00, 0x01, 0x61, 0x62, 0xFE, 0xFF];
    let mut e: Vec<u8> = (0..len)
        .map(|i| {
            if i < 3 {
                alphabet[below(rt, alphabet.len())]
            } else {
                rt.next_u64() as u8
            }
        })
        .collect();
    if len > 0 && rt.next_u64().is_multiple_of(3) {
        e[len - 1] = 0xFF;
    }
    e
}

const STEM: usize = 280;

/// Returns an entry of `gen_entry`, or, two times in three, one whose first
/// `STEM` bytes repeat its first 3 and whose last at least 8 are random.
fn gen_stemmed(rt: &SimRuntime, max_len: usize) -> Vec<u8> {
    let mut e = gen_entry(rt, max_len);
    if rt.next_u64().is_multiple_of(3) || e.len() < 3 {
        return e;
    }
    let len = e.len().max(STEM + 8).min(max_len);
    e.resize(len, 0);
    for i in 3..len {
        e[i] = if i < STEM {
            e[i % 3]
        } else {
            rt.next_u64() as u8
        };
    }
    e
}

fn gen_bound(rt: &SimRuntime, max_len: usize) -> Bound<Vec<u8>> {
    match below(rt, 3) {
        0 => Bound::Unbounded,
        1 => Bound::Included(gen_stemmed(rt, max_len)),
        _ => Bound::Excluded(gen_stemmed(rt, max_len)),
    }
}

fn valid_range(lo: &Bound<Vec<u8>>, hi: &Bound<Vec<u8>>) -> bool {
    match (lo, hi) {
        (Bound::Included(l), Bound::Included(h)) => l <= h,
        (Bound::Included(l) | Bound::Excluded(l), Bound::Excluded(h) | Bound::Included(h)) => l < h,
        _ => true,
    }
}

fn scan(
    pager: &Pager<SimRuntime>,
    tree: &BTree,
    lo: &Bound<Vec<u8>>,
    hi: &Bound<Vec<u8>>,
) -> Vec<Vec<u8>> {
    tree.range(
        lo.as_ref().map(Vec::as_slice),
        hi.as_ref().map(Vec::as_slice),
    )
    .collect(pager)
    .expect("scan")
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

/// Delete the entries of `doomed` from `tree`, in one pass. Returns each entry the pass met and
/// deleted, in the order it met them, and how many leaves it visited.
fn remove(
    pager: &Pager<SimRuntime>,
    tree: &BTree,
    doomed: &BTreeSet<Vec<u8>>,
) -> (Vec<Vec<u8>>, usize) {
    let (mut met, mut leaves) = (Vec::new(), 1);
    let keep = |e: &[u8]| {
        let doomed = doomed.contains(e);
        if doomed {
            met.push(e.to_vec());
        }
        !doomed
    };
    let mut between = || {
        leaves += 1;
        true
    };
    let walk = tree.retain(pager, keep, &mut between).expect("retain");
    assert_eq!(walk, Walk::Done(met.len()));
    (met, leaves)
}

const WINDOW: usize = 2000;

/// The entries a deleting pass of a random workload is given.
const DOOMED: usize = 100;

/// Run a random workload of `ops` operations against a `BTreeSet` model, an operation that
/// deletes giving an entry to the next deleting pass.
///
/// Every window of operations must average at most one page read per level, a pass counted as an
/// operation for each leaf it visits, with the pool far smaller than the tree.
fn model_run(seed: u64, ops: usize, expected_height: u16) {
    let mut sim = Sim::new(seed, Config::default());
    finished(&mut sim, |rt| {
        let reads = rt.counted(Match::kind(OpKind::Read));
        let pager = &mut Pager::create(rt.clone(), &options(FRAMES)).expect("create");
        let rt = &rt;
        let tree = BTree::create(pager, OWNER).expect("create tree");
        let max = BTree::max_entry_len(PAGE);
        let mut model: BTreeSet<Vec<u8>> = BTreeSet::new();
        let mut doomed = BTreeSet::new();
        let (mut window_reads, mut visited) = (0, 0);
        for op in 0..ops {
            let before = reads.get();
            match below(rt, 20) {
                0..=11 => {
                    let e = gen_stemmed(rt, max);
                    let fresh = !model.contains(&e);
                    assert_eq!(tree.insert(pager, &e), Ok(fresh), "insert {e:x?}");
                    model.insert(e);
                }
                12..=15 => {
                    let e = if !model.is_empty() && rt.next_u64().is_multiple_of(4) {
                        let lo = gen_stemmed(rt, max);
                        let first = model.range(lo..).next().or(model.iter().next());
                        first.cloned().unwrap()
                    } else {
                        gen_stemmed(rt, max)
                    };
                    doomed.insert(e);
                    if doomed.len() == DOOMED {
                        let (met, leaves) = remove(pager, &tree, &doomed);
                        let present: Vec<_> = model.intersection(&doomed).cloned().collect();
                        assert_eq!(met, present, "op {op}");
                        for e in std::mem::take(&mut doomed) {
                            model.remove(&e);
                            assert!(!holds(pager, &tree, &e), "{e:x?}");
                        }
                        visited += leaves;
                    }
                }
                16 | 17 => {
                    let (lo, hi) = (gen_bound(rt, max), gen_bound(rt, max));
                    if valid_range(&lo, &hi) {
                        let expected: Vec<Vec<u8>> = model
                            .range((lo.clone(), hi.clone()))
                            .take(SCAN)
                            .cloned()
                            .collect();
                        let cursor = tree.range(
                            lo.as_ref().map(Vec::as_slice),
                            hi.as_ref().map(Vec::as_slice),
                        );
                        assert_eq!(first_scan(pager, cursor), expected, "{lo:x?} {hi:x?}");
                    }
                }
                18 => {
                    let p = gen_entry(rt, 6);
                    let expected: Vec<Vec<u8>> = model
                        .range(p.clone()..)
                        .take_while(|e| e.starts_with(&p))
                        .take(SCAN)
                        .cloned()
                        .collect();
                    let found = first_scan(pager, tree.prefix(&p));
                    assert_eq!(found, expected, "prefix {p:x?}");
                }
                _ => {
                    let e = gen_stemmed(rt, max);
                    assert_eq!(holds(pager, &tree, &e), model.contains(&e));
                }
            }
            window_reads += reads.get() - before;
            visited += 1;
            if (op + 1) % WINDOW == 0 || op + 1 == ops {
                let height = usize::from(tree.height(pager).unwrap());
                assert!(
                    window_reads <= ((height + 1) * visited) as u64,
                    "{window_reads} page reads in the window of {visited} leaves visited to {op}, height {height}"
                );
                (window_reads, visited) = (0, 0);
                let all: Vec<Vec<u8>> = model.iter().cloned().collect();
                assert_eq!(tree.verify(pager).expect("verify"), all, "op {op}");
            }
        }
        assert!(
            tree.height(pager).unwrap() >= expected_height,
            "height {:?} with {} entries",
            tree.height(pager),
            model.len()
        );
    });
}

/// Returns the first `SCAN` entries of `cursor`.
fn first_scan<R: Runtime>(pager: &Pager<R>, mut cursor: Cursor) -> Vec<Vec<u8>> {
    let mut found = Vec::new();
    while found.len() < SCAN
        && let Some(e) = cursor.next(pager).expect("scan")
    {
        found.push(e);
    }
    found
}

#[test]
fn random_operations_match_a_btreemap() {
    model_run(1, 12_000, 3);
    let runs = sweep(2..5).map(|seed| model_run(seed, 5_000, 2)).count();
    assert_reached("seeded model runs", runs, 1);
}

#[test]
fn ascending_and_descending_inserts_split_cleanly() {
    with_pager(9, |_, pager| {
        let up = BTree::create(pager, OWNER).unwrap();
        let down = BTree::create(pager, OWNER + 1).unwrap();
        let entry = |i: u32| {
            let mut e = vec![0xAB; 112];
            e.extend_from_slice(&i.to_be_bytes());
            e.resize(120, 0xAB);
            e
        };
        for i in 0..3000 {
            assert_eq!(up.insert(pager, &entry(i)), Ok(true));
            assert_eq!(down.insert(pager, &entry(2999 - i)), Ok(true));
        }
        let all: Vec<Vec<u8>> = (0..3000).map(entry).collect();
        assert_eq!(up.verify(pager).unwrap(), all);
        assert_eq!(down.verify(pager).unwrap(), all);
        assert!(up.height(pager).unwrap() >= 2);
        let even: BTreeSet<Vec<u8>> = (0..3000).step_by(2).map(entry).collect();
        let (met, _) = remove(pager, &up, &even);
        assert!(met.iter().eq(&even));
        let odd: Vec<Vec<u8>> = (0..3000).filter(|i| i % 2 == 1).map(entry).collect();
        assert_eq!(up.verify(pager).unwrap(), odd);
        let from = entry(1001);
        let to = entry(1011);
        let got = scan(pager, &up, &Bound::Excluded(from), &Bound::Included(to));
        assert_eq!(got, [1003, 1005, 1007, 1009, 1011].map(entry));
    });
}

fn tid(page: u64, slot: u16) -> Tid {
    Tid::new(page, slot).unwrap()
}

#[test]
fn entries_order_by_key_then_constructor_then_tid() {
    with_pager(20, |rt, pager| {
        let ctors: BTreeSet<CtorId> = [0, 1, 239, 240, 70_000].map(CtorId::from_raw).into();
        let index = Index::create(pager, OWNER, key_schema(), ctors.clone()).unwrap();
        let ctor_list: Vec<CtorId> = ctors.iter().copied().collect();
        let mut model: BTreeSet<(i64, CtorId, Tid)> = BTreeSet::new();
        for _ in 0..4000 {
            let key = [i64::MIN, -300, -1, 0, 1, 2, 77, i64::MAX][below(rt, 8)];
            let ctor = ctor_list[below(rt, ctor_list.len())];
            let t = tid(below(rt, 1 << 20) as u64, below(rt, 300) as u16);
            let entry = Entry {
                key: vec![Value::I64(key)],
                ctor,
                tid: t,
            };
            assert_eq!(
                index.insert(pager, &entry),
                Ok(model.insert((key, ctor, t)))
            );
        }
        let to_entry = |(k, c, t): &(i64, CtorId, Tid)| Entry {
            key: vec![Value::I64(*k)],
            ctor: *c,
            tid: *t,
        };
        let all: Vec<Entry> = model.iter().map(to_entry).collect();
        assert_eq!(
            index.range(pager, Bound::Unbounded, Bound::Unbounded),
            Ok(all)
        );
        for key in [i64::MIN, -1, 0, 77, i64::MAX, 5] {
            let of_key: Vec<Entry> = model.iter().filter(|e| e.0 == key).map(to_entry).collect();
            assert_eq!(index.probe(pager, &[Value::I64(key)]), Ok(of_key));
            for &ctor in &ctors {
                let of_ctor: Vec<Entry> = model
                    .iter()
                    .filter(|e| e.0 == key && e.1 == ctor)
                    .map(to_entry)
                    .collect();
                let mut held = index.probe(pager, &[Value::I64(key)]).unwrap();
                held.retain(|e| e.ctor == ctor);
                assert_eq!(held, of_ctor);
            }
        }
        let between: Vec<Entry> = model
            .iter()
            .filter(|e| e.0 > -300 && e.0 <= 2)
            .map(to_entry)
            .collect();
        assert_eq!(
            index.range(
                pager,
                Bound::Excluded(&[Value::I64(-300)]),
                Bound::Included(&[Value::I64(2)])
            ),
            Ok(between)
        );
        let first = model.iter().next().map(to_entry).unwrap();
        for deleted in [1, 0] {
            let walk = index.retain(pager, |e| *e != first, &mut || true);
            assert_eq!(walk, Ok(Walk::Done(deleted)));
        }
        let left = model.iter().skip(1).map(to_entry).collect();
        assert_eq!(
            index.range(pager, Bound::Unbounded, Bound::Unbounded),
            Ok(left)
        );
    });
}

#[test]
#[should_panic(expected = "is not in the index's constructor set")]
fn an_entry_of_a_constructor_outside_the_set_is_refused() {
    with_pager(22, |_, pager| {
        let index =
            Index::create(pager, OWNER, key_schema(), [CtorId::from_raw(1)].into()).unwrap();
        index
            .insert(
                pager,
                &Entry {
                    key: vec![Value::I64(1)],
                    ctor: CtorId::from_raw(2),
                    tid: tid(1, 1),
                },
            )
            .unwrap();
    });
}

/// What the client knows, kept outside the simulated process so it survives crashes.
#[derive(Default)]
struct World {
    root: Option<Pid>,
    /// Each operation begun, an insert when true, in order.
    ops: Vec<(bool, Vec<u8>)>,
    /// Every operation before this one is durable.
    durable: usize,
    /// The recorded events before and after each insert of the last run.
    spans: Vec<(usize, usize)>,
}

fn crash_options() -> Options {
    Options {
        pool_frames: 5,
        ..options(FRAMES)
    }
}

/// The inserts and passes of a run of a crash workload.
const STEPS: usize = 440;

/// The entries a deleting pass of a crash workload is given.
const RUN: usize = 20;

/// Run `steps` random inserts and passes deleting up to [`RUN`] entries inserted before, forcing
/// the log now and then. When `prefixed`, the inserted entries are `split_entry`s, which share a
/// long prefix.
fn crash_workload(rt: SimRuntime, world: &Mutex<World>, steps: usize, prefixed: bool) {
    let (pager, _) = Pager::open(rt.clone(), &crash_options()).expect("open");
    let tree = BTree::open(world.lock().unwrap().root.unwrap(), OWNER);
    let max = 200;
    for _ in 0..steps {
        if below(&rt, 50) > 0 {
            let e = if prefixed {
                split_entry(below(&rt, 1 << 20) as u32)
            } else {
                gen_entry(&rt, max)
            };
            world.lock().unwrap().ops.push((true, e.clone()));
            let start = rt.recorded();
            tree.insert(&pager, &e).expect("insert");
            world.lock().unwrap().spans.push((start, rt.recorded()));
        } else {
            let mut w = world.lock().unwrap();
            let inserts: BTreeSet<&Vec<u8>> = w.ops.iter().filter(|o| o.0).map(|o| &o.1).collect();
            if inserts.is_empty() {
                continue;
            }
            let first = below(&rt, inserts.len());
            let run: BTreeSet<_> = inserts.into_iter().skip(first).take(RUN).cloned().collect();
            w.ops.extend(run.iter().map(|e| (false, e.clone())));
            drop(w);
            remove(&pager, &tree, &run);
        }
        match below(&rt, 30) {
            0..=2 => {
                pager.flush_log();
                let mut w = world.lock().unwrap();
                w.durable = w.ops.len();
            }
            3 => {
                pager.flush_pages(1 + below(&rt, 4));
            }
            4 => pager.checkpoint(),
            _ => {}
        }
    }
    pager.flush_log();
    let mut w = world.lock().unwrap();
    w.durable = w.ops.len();
}

fn apply(model: &mut BTreeSet<Vec<u8>>, op: &(bool, Vec<u8>)) {
    if op.0 {
        model.insert(op.1.clone());
    } else {
        model.remove(&op.1);
    }
}

/// Returns the number of splits incomplete in the forced state after the
/// first `at` events of `recording`.
fn incomplete_at(recording: &Recording, at: usize, root: Pid, seed: u64) -> usize {
    let files = recording.images(at, 1, seed).swap_remove(0);
    let mut sim = Sim::with_files(seed, Config::default(), files);
    let mut n = 0;
    finished(&mut sim, |rt| {
        let (pager, _) = Pager::open(rt, &crash_options()).expect("reopen");
        n = repair(&pager, &BTree::open(root, OWNER)).expect("repair");
    });
    n
}

/// Run the workload to its end, recording it, and replace `sim` by the forced
/// state at the last log force inside an operation. When `prefixed`, take
/// the first such force that leaves a split incomplete, if there is one.
fn crash_at_a_flush(sim: &mut Sim, world: &Arc<Mutex<World>>, seed: u64, prefixed: bool) {
    let durable = {
        let mut w = world.lock().unwrap();
        w.spans.clear();
        w.durable
    };
    sim.record();
    let w = world.clone();
    finished(sim, move |rt| crash_workload(rt, &w, STEPS, prefixed));
    let recording = sim.recording();
    let flushes = recording.flushes();
    let mut w = world.lock().unwrap();
    let root = w.root.unwrap();
    let inside: Vec<usize> = flushes
        .iter()
        .copied()
        .filter(|&f| w.spans.iter().any(|&(s, e)| s < f && f < e))
        .collect();
    let at = inside
        .iter()
        .find(|&&f| prefixed && incomplete_at(&recording, f, root, seed) > 0)
        .or(inside.last())
        .or(flushes.last())
        .copied()
        .expect("the workload forces the log");
    let files = recording.images(at, 1, seed).swap_remove(0);
    *sim = Sim::with_files(seed, crash_config(), files);
    w.durable = durable;
}

/// What the runs of `crash_rounds` reached.
#[derive(Default)]
struct Reached {
    crashes: usize,
    repaired: usize,
    height: u16,
}

/// Returns what checking the tree `world` holds in a reopened file finds wrong, adding what it
/// reached to `reached`. The tree must verify, repair once and then not again, pass the
/// whole-file `verify`, and hold the entries of a prefix of its operations at least as long as
/// the durable one, to which the world's operations are then cut.
fn restarted(rt: SimRuntime, world: &Mutex<World>, reached: &mut Reached) -> Reopen {
    let root = world.lock().unwrap().root.unwrap();
    let (pager, _) = Pager::open(rt, &crash_options()).expect("reopen");
    let tree = BTree::open(root, OWNER);
    let entries = match tree.verify(&pager) {
        Ok(entries) => entries,
        Err(e) => {
            return Reopen::found(vec![format!("the tree fails its check: {e:?}")]);
        }
    };
    let mut problems = Vec::new();
    reached.repaired += repair(&pager, &tree).expect("repair");
    reached.height = reached.height.max(tree.height(&pager).expect("height"));
    let again = repair(&pager, &tree);
    if again != Ok(0) {
        problems.push(format!("a second repair answers {again:?}"));
    }
    if tree.verify(&pager).as_ref() != Ok(&entries) {
        problems.push("the repaired tree holds other entries".into());
    }
    let inventory = Inventory {
        trees: vec![tree],
        ..Inventory::default()
    };
    problems.extend(verify_after_crash(&pager, &inventory));
    pager.flush_log();
    let mut w = world.lock().unwrap();
    let mut model = BTreeSet::new();
    for op in &w.ops[..w.durable] {
        apply(&mut model, op);
    }
    let mut kept = None;
    for k in w.durable..=w.ops.len() {
        if model.iter().eq(entries.iter()) {
            kept = Some(k);
            break;
        }
        if k < w.ops.len() {
            apply(&mut model, &w.ops[k]);
        }
    }
    match kept {
        Some(k) => {
            w.ops.truncate(k);
            w.durable = k;
        }
        None => problems.push(format!(
            "{} entries match no prefix of {} operations from {}",
            entries.len(),
            w.ops.len(),
            w.durable
        )),
    }
    Reopen::found(problems)
}

/// Returns what `rounds` runs crashed at a time reached, and as many runs cut at a
/// log force inside an operation.
///
/// The first two runs insert entries sharing a long prefix, the shape that leaves splits
/// incomplete, and the first cut seeks a force that leaves one.
#[must_use]
fn crash_rounds(seed: u64, rounds: usize) -> Reached {
    let mut sim = Sim::new(seed, crash_config());
    let world = Arc::new(Mutex::new(World::default()));
    let w = world.clone();
    finished(&mut sim, move |rt| {
        let pager = Pager::create(rt, &crash_options()).expect("create");
        let tree = BTree::create(&pager, OWNER).expect("create tree");
        pager.flush_log();
        w.lock().unwrap().root = Some(tree.root());
    });
    let mut reached = Reached::default();
    let rounds = Rounds::new(2 * rounds, 2_000, 200_000);
    let out = crash_loop(
        &mut sim,
        seed,
        crash_config().faults,
        rounds,
        &mut |r| {
            let round = r.index();
            let prefixed = round < 2;
            if round % 2 == 0 {
                let w = world.clone();
                r.crash(Box::new(move |rt| crash_workload(rt, &w, STEPS, prefixed)));
            } else {
                let sim = r.sim();
                sim.set_faults(crash_config().faults);
                crash_at_a_flush(sim, &world, seed * 1000 + round as u64, round == 1);
            }
        },
        &mut |rt, _| restarted(rt, &world, &mut reached),
    );
    reached.crashes = out.crashed();
    reached
}

#[test]
fn a_crashed_tree_recovers_a_prefix_of_its_operations() {
    const SEEDS: Range<u64> = 0..6;
    let mut crashes = 0;
    let mut repaired = 0;
    let mut height = 0;
    for seed in sweep(SEEDS) {
        let reached = crash_rounds(seed, 6);
        crashes += reached.crashes;
        repaired += reached.repaired;
        height = height.max(reached.height);
    }
    assert!(crashes >= share(SEEDS, 10), "only {crashes} crashes");
    assert_reached("incomplete splits repaired", repaired, share(SEEDS, 3));
    assert!(
        height >= 2,
        "no recovered tree had a root two levels above its leaves"
    );
}

/// Returns an entry whose first 300 bytes every entry shares, so that
/// separators stay long and the tree grows tall.
fn split_entry(i: u32) -> Vec<u8> {
    let mut e = vec![0x5A; 300];
    e.extend_from_slice(&i.to_be_bytes());
    e.resize(400, 0x5A);
    e
}

const SPLIT_ENTRIES: u32 = 200;

/// Returns what `body` makes of the tree a crash leaves in `files`.
///
/// The recovered tree must verify and hold only inserted entries; once
/// `body` has inserted them all, no split may be left to repair.
fn recover_and(
    files: BTreeMap<String, Vec<u8>>,
    root: Pid,
    at: usize,
    body: impl FnOnce(&BTree, &Pager<SimRuntime>) -> usize + Send,
) -> usize {
    let mut replay = Sim::with_files(at as u64, Config::default(), files);
    let mut found = 0;
    finished(&mut replay, |rt| {
        let (pager, _) = Pager::open(rt, &crash_options()).expect("reopen");
        let tree = BTree::open(root, OWNER);
        let entries = tree.verify(&pager).expect("verify the recovered tree");
        let all: Vec<Vec<u8>> = (0..SPLIT_ENTRIES).map(split_entry).collect();
        assert!(
            entries.iter().all(|e| all.contains(e)),
            "flush boundary {at}"
        );
        found = body(&tree, &pager);
        assert_eq!(repair(&pager, &tree), Ok(0), "flush boundary {at}");
        assert_eq!(
            tree.verify(&pager).as_ref(),
            Ok(&all),
            "flush boundary {at}"
        );
        let inventory = Inventory {
            trees: vec![tree],
            ..Inventory::default()
        };
        let problems = verify_after_crash(&pager, &inventory);
        assert!(problems.is_empty(), "flush boundary {at}: {problems:#?}");
    });
    found
}

fn insert_all(tree: &BTree, pager: &Pager<SimRuntime>) {
    for i in 0..SPLIT_ENTRIES {
        tree.insert(pager, &split_entry(i)).expect("insert");
    }
}

fn repair_and_insert(tree: &BTree, pager: &Pager<SimRuntime>) -> usize {
    let n = repair(pager, tree).expect("repair");
    insert_all(tree, pager);
    n
}

/// Record scattered inserts beside a thread forcing the log, switching threads
/// at page accesses, so that a split and its parent's update often fall in
/// different log batches.
fn record_splits() -> (Sim, Pid) {
    let mut sim = Sim::new(
        31,
        Config {
            switch_rate: 0.3,
            ..Config::default()
        },
    );
    let mut root = Pid::from_raw(0);
    finished(&mut sim, |rt| {
        let pager = Pager::create(rt, &crash_options()).expect("create");
        root = BTree::create(&pager, OWNER).expect("create tree").root();
        pager.flush_log();
    });
    sim.record();
    finished(&mut sim, |rt| {
        let (pager, _) = Pager::open(rt.clone(), &crash_options()).expect("open");
        let pager = Arc::new(pager);
        let done = Arc::new(AtomicBool::new(false));
        let forcer = {
            let (pager, done, clock) = (pager.clone(), done.clone(), rt.clone());
            rt.spawn("forcer", move || {
                while !done.load(Relaxed) {
                    pager.flush_log();
                    clock.yield_now();
                }
            })
        };
        let tree = BTree::open(root, OWNER);
        for i in 0..SPLIT_ENTRIES {
            let e = split_entry(i * 97 % SPLIT_ENTRIES);
            assert_eq!(tree.insert(&pager, &e), Ok(true));
        }
        done.store(true, Relaxed);
        rt.join(forcer);
        pager.flush_log();
    });
    (sim, root)
}

#[test]
fn a_repair_pass_or_an_insert_finishes_every_split_a_crash_leaves_incomplete() {
    let (sim, root) = record_splits();
    let recording = sim.recording();
    let deep = profile::every_case();
    let mut incomplete = 0;
    for at in profile::spread(&recording.flushes(), if deep { u64::MAX } else { 64 }) {
        let files = recording.images(at, 1, at as u64).swap_remove(0);
        let found = recover_and(files.clone(), root, at, repair_and_insert);
        if found > 0 {
            incomplete += found;
            recover_and(files, root, at, |tree, pager| {
                insert_all(tree, pager);
                0
            });
        }
    }
    assert_reached("an incomplete split", incomplete, if deep { 5 } else { 3 });
}

#[test]
fn an_index_keeps_the_entries_of_one_key_as_postings() {
    with_pager(24, |rt, pager| {
        let ctors: BTreeSet<CtorId> = [
            CtorId::from_raw(0),
            CtorId::from_raw(1),
            CtorId::from_raw(300),
        ]
        .into();
        let index = Index::create(pager, OWNER, key_schema(), ctors.clone()).unwrap();
        let ctor_list: Vec<CtorId> = ctors.iter().copied().collect();
        let mut model: BTreeSet<(i64, CtorId, Tid)> = BTreeSet::new();
        let to_entry = |(k, c, t): &(i64, CtorId, Tid)| Entry {
            key: vec![Value::I64(*k)],
            ctor: *c,
            tid: *t,
        };
        let mut doomed = BTreeSet::new();
        for step in 0..12_000 {
            let key = [-7, 0, 1, 2, 9_000_000_000][below(rt, 5)];
            let ctor = ctor_list[below(rt, ctor_list.len())];
            let t = tid(below(rt, 1 << 30) as u64, below(rt, 400) as u16);
            if below(rt, 10) < 3 && !model.is_empty() {
                let probe = (key, ctor, t);
                let victim = *model
                    .range(probe..)
                    .next()
                    .unwrap_or(model.iter().next().unwrap());
                doomed.insert(victim);
                if doomed.len() == DOOMED {
                    let mut met = Vec::new();
                    let keep = |e: &Entry| {
                        let Value::I64(key) = e.key[0] else {
                            panic!("an entry of another schema: {e:?}");
                        };
                        let e = (key, e.ctor, e.tid);
                        let doomed = doomed.contains(&e);
                        if doomed {
                            met.push(e);
                        }
                        !doomed
                    };
                    let walk = index.retain(pager, keep, &mut || true);
                    assert_eq!(walk, Ok(Walk::Done(DOOMED)));
                    assert!(met.iter().eq(&doomed));
                    model.retain(|e| !doomed.contains(e));
                    doomed.clear();
                }
            } else {
                let e = (key, ctor, t);
                assert_eq!(index.insert(pager, &to_entry(&e)), Ok(model.insert(e)));
            }
            if step % 3000 == 0 {
                let all: Vec<Entry> = model.iter().map(to_entry).collect();
                assert_eq!(
                    index.range(pager, Bound::Unbounded, Bound::Unbounded),
                    Ok(all)
                );
            }
        }
        let all: Vec<Entry> = model.iter().map(to_entry).collect();
        assert_eq!(
            index.range(pager, Bound::Unbounded, Bound::Unbounded),
            Ok(all)
        );
        assert_eq!(index.tree().verify(pager).unwrap().len(), model.len());
        for key in [-7, 0, 9_000_000_000, 5] {
            let of_key: Vec<Entry> = model.iter().filter(|e| e.0 == key).map(to_entry).collect();
            assert_eq!(index.probe(pager, &[Value::I64(key)]), Ok(of_key));
        }
        let plain = BTree::create(pager, OWNER + 1).unwrap();
        let mut shuffled: Vec<_> = model.iter().collect();
        for i in (1..shuffled.len()).rev() {
            shuffled.swap(i, below(rt, i + 1));
        }
        for e in shuffled {
            let bytes = key_schema().encode_entry(&to_entry(e)).unwrap();
            assert_eq!(plain.insert(pager, &bytes), Ok(true));
        }
        let pages = index.tree().pages(pager).unwrap().len();
        let whole = plain.pages(pager).unwrap().len();
        assert!(
            pages * 3 < whole * 2,
            "{pages} pages, {whole} without postings"
        );
    });
}

#[test]
fn a_bulk_build_stops_between_pages_and_names_what_it_wrote() {
    let mut sim = Sim::new(93, Config::default());
    finished(&mut sim, |rt| {
        let pager = Pager::create(rt, &options(64)).unwrap();
        let entries: Vec<Vec<u8>> = (0..5000u32).map(|i| i.to_be_bytes().to_vec()).collect();
        let mut made = Vec::new();
        let asked = std::cell::Cell::new(0);
        let stop = || {
            asked.set(asked.get() + 1);
            asked.get() == 3
        };
        let got = BTree::bulk(
            &pager,
            7,
            entries.into_iter().map(Ok::<_, BuildError>),
            &mut made,
            &stop,
        );
        assert_eq!(Some(BuildError::Stopped), got.err());
        assert_eq!(2, made.len(), "every page written is named");
    });
}

/// Returns `n` entries sharing a 600-byte prefix, so that a few fill a leaf and the separators of
/// a few fill an inner page.
fn long_entries(n: u32) -> Vec<Vec<u8>> {
    (0..n)
        .map(|i| {
            let mut e = vec![b'p'; 600];
            e.extend_from_slice(&i.to_be_bytes());
            e
        })
        .collect()
}

#[test]
fn a_filled_tree_holds_its_entries_and_takes_inserts_at_every_height() {
    let mut sim = Sim::new(94, Config::default());
    finished(&mut sim, |rt| {
        let pager = Pager::create(rt, &options(FRAMES)).unwrap();
        let mut heights = BTreeSet::new();
        for (k, n) in [0, 1, 6, 16, 60, 600].into_iter().enumerate() {
            let tree = BTree::create(&pager, OWNER + k as u32).unwrap();
            let entries = long_entries(n);
            let filled: Vec<Vec<u8>> = entries.iter().step_by(2).cloned().collect();
            tree.fill(&pager, filled.iter().cloned().collect()).unwrap();
            assert_eq!(Ok(filled), tree.verify(&pager), "{n} entries");
            assert!(tree.reachable(&pager).1, "{n} entries");
            heights.insert(tree.height(&pager).unwrap());
            for e in entries.iter().skip(1).step_by(2) {
                assert_eq!(Ok(true), tree.insert(&pager, e), "{n} entries");
            }
            assert_eq!(Ok(entries), tree.verify(&pager), "{n} entries");
        }
        assert!(
            heights.is_superset(&BTreeSet::from([0, 1, 2])),
            "heights {heights:?}"
        );
    });
}

#[test]
fn a_fill_of_a_tree_holding_an_entry_or_a_link_is_refused_and_writes_nothing() {
    let mut sim = Sim::new(95, Config::default());
    finished(&mut sim, |rt| {
        let pager = Pager::create(rt, &options(FRAMES)).unwrap();
        for (k, n) in [1, 60].into_iter().enumerate() {
            let tree = BTree::create(&pager, OWNER + k as u32).unwrap();
            let held = long_entries(n);
            for e in &held {
                assert_eq!(Ok(true), tree.insert(&pager, e), "{n} entries");
            }
            let pages = tree.reachable(&pager);
            assert_eq!(
                Err(Error::Rot(Rot::NotEmpty(tree.root()))),
                tree.fill(&pager, BTreeSet::from([b"q".to_vec()])),
                "{n} entries"
            );
            assert_eq!(Ok(held), tree.verify(&pager), "{n} entries");
            assert_eq!(pages, tree.reachable(&pager), "{n} entries");
        }
    });
}

/// The constructor the index of [`index_holding`] holds entries of, and one it does not.
const HELD: CtorId = CtorId::from_raw(1);
const STRAY: CtorId = CtorId::from_raw(2);

/// Returns the entry of constructor `ctor` of key `k`, padded to 150 bytes so that a few hundred
/// fill several leaves.
fn padded(k: &str, ctor: CtorId) -> Entry {
    Entry {
        key: vec![Value::Text(format!("{k:.<150}"))],
        ctor,
        tid: tid(1, 1),
    }
}

/// Returns an index of several leaves whose tree also holds `stray`.
fn index_holding(pager: &Pager<SimRuntime>, stray: &Entry) -> Index {
    let schema = KeySchema::new(vec![(KeyType::Scalar(Scalar::Text), Dir::Asc)]);
    let index = Index::create(pager, OWNER, schema, BTreeSet::from([HELD])).unwrap();
    for i in 0..300 {
        let entry = padded(&format!("k{i:04}"), HELD);
        assert!(index.insert(pager, &entry).unwrap());
    }
    let stray = index.schema().encode_entry(stray).unwrap();
    assert!(index.tree().insert(pager, &stray).unwrap());
    index
}

/// Returns the leaf of `index` holding `entry`.
fn leaf_of(pager: &Pager<SimRuntime>, index: &Index, entry: &Entry) -> Pid {
    let entry = index.schema().encode_entry(entry).unwrap();
    let leaf = index.tree().leaf_holding(pager, &entry).unwrap();
    leaf.expect("a leaf holds it")
}

#[test]
fn a_stray_refusal_follows_a_split_that_moves_its_entry_right() {
    let mut sim = Sim::new(141, Config::default());
    finished(&mut sim, |rt| {
        let pager = Arc::new(Pager::create(rt, &options(FRAMES)).unwrap());
        let stray = padded("k0150x", STRAY);
        let index = Arc::new(index_holding(&pager, &stray));
        let first = leaf_of(&pager, &index, &stray);
        let moved = Arc::new(Mutex::new(None));
        let (by, of, at, to) = (pager.clone(), index.clone(), stray.clone(), moved.clone());
        let at_leaf = |s| s == Step::Judging(Judging::Leaf);
        pager.steps().set_once(at_leaf, move |_| {
            for j in 0..200 {
                let below = padded(&format!("k0150a{j:04}"), HELD);
                of.insert(&by, &below).unwrap();
                let now = leaf_of(&by, &of, &at);
                if now != first {
                    *to.lock().unwrap() = Some(now);
                    return;
                }
            }
            panic!("200 inserts below the stray split no leaf past it");
        });
        let got = index.refuse_stray(&pager, &stray);
        let now = moved.lock().unwrap().expect("the hook split the leaf");
        let damage = crate::storage::Damage::Shape(crate::storage::Shape::Stray);
        assert_eq!(
            Error::Page(crate::storage::PageError { pid: now, damage }),
            got
        );
        assert_eq!(BTreeMap::from([(now, damage)]), pager.damaged());
    });
}

#[test]
fn a_stray_refusal_of_an_entry_its_leaf_lacks_is_malformed_and_refuses_nothing() {
    with_pager(142, |_, pager| {
        let held = padded("k0150x", STRAY);
        let index = index_holding(pager, &held);
        let leaf = leaf_of(pager, &index, &held);
        let absent = padded("k0150y", STRAY);
        assert_eq!(
            Error::Rot(Rot::Malformed(leaf)),
            index.refuse_stray(pager, &absent)
        );
        assert_eq!(BTreeMap::new(), pager.damaged());
    });
}
