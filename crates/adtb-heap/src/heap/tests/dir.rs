use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::sync::mpsc;
use std::time::Duration;

use adtb_sys::os::{Backend, OsRuntime};
use adtb_sys::runtime::Threads;
use adtb_testkit::scratch::Scratch;

use crate::heap::{Error, FieldType, Heap, LargeStore, Refused};
use crate::key::{Scalar, Value};
use crate::mvcc::Fate;
use crate::mvcc::Xid;
use crate::verify::{Finding, Problem, verify_store};
use adtb_store::storage::{
    self, Damage, Options, PageError, PageKind, Pager, Pid, Quarantine, Shape, Stopped,
};
use adtb_store::storage::{Holder, Phase};

use super::super::blame::{Blame, Holds};
use super::super::page::{Arrangement, CONTENTS, HeapPage};
use super::super::stage::Stage;
use super::super::vm::{self, Vm};
use super::super::write::{Level, Rank};
use super::{CAPACITY, COUNT, Fit, LEVEL, Space, VM, entry, level, max_fanout, root_of, set_word};

fn pager(scratch: &Scratch) -> Pager<OsRuntime> {
    let rt = OsRuntime::new(scratch.path(), Backend::Pool { threads: 1 });
    Pager::create(rt, &Options::new("dir.adt")).unwrap()
}

fn empty(pager: &Pager<OsRuntime>, fanout: u16) -> Space {
    let root = pager.allocate(1, PageKind::FreeSpaceMap, 7).unwrap();
    let format = |p: &mut [&mut [u8]]| root_of(p[0], fanout, None);
    pager.update(&[root], format).unwrap();
    Space::open(7, root)
}

/// Returns a space of `pages` pages whose directory pages hold two entries each.
fn space(pager: &Pager<OsRuntime>, pages: usize) -> Space {
    let space = empty(pager, 2);
    for _ in 0..pages {
        space
            .append(pager, space.root(), Arrangement::Slotted)
            .unwrap();
    }
    space
}

fn put_u16(pager: &Pager<OsRuntime>, pid: Pid, at: usize, value: u16) {
    pager
        .update(&[pid], |p| {
            p[0][at..at + 2].copy_from_slice(&value.to_le_bytes());
        })
        .unwrap();
}

/// Returns a heap whose map has a root at level 1 over two leaves, and its directory's root then
/// its map's pages.
fn heap_over_two_leaves(pager: &Pager<OsRuntime>, id: u32) -> (Heap, Vec<Pid>) {
    let row = vec![FieldType::Scalar(Scalar::I64)];
    let heap = Heap::create_with_fanout(pager, id, id + 100, row, 2).unwrap();
    let map = Space::open(id, heap.root()).vm(&mut Stage::new(), pager);
    let reach = vm::reach(pager.page_size(), 0);
    Vm::open(map.unwrap().unwrap(), id, heap.root())
        .extend(pager, Pid::from_raw(reach))
        .unwrap();
    let owned = heap.owned_pages(pager).unwrap();
    assert_eq!(
        4,
        owned.len(),
        "a directory root, a map root and two leaves"
    );
    (heap, owned)
}

fn set_map(pager: &Pager<OsRuntime>, root: Pid, map: Pid) {
    pager
        .update(&[root], |p| {
            p[0][VM..VM + 8].copy_from_slice(&map.get().to_le_bytes());
        })
        .unwrap();
}

/// Point the one entry of `parent` that names `child` at `unwritten`, a page never written,
/// which reads as zeros.
fn redirect(pager: &Pager<OsRuntime>, parent: Pid, child: Pid, unwritten: Pid) {
    const LOW: u64 = (1 << 48) - 1;
    pager
        .update(&[parent], |p| {
            let at: Vec<usize> = (CONTENTS..p[0].len())
                .step_by(8)
                .filter(|&at| {
                    let word = u64::from_le_bytes(p[0][at..at + 8].try_into().unwrap());
                    word & LOW == child.get()
                })
                .collect();
            assert_eq!(1, at.len(), "{parent:?} names {child:?} once");
            let word = u64::from_le_bytes(p[0][at[0]..at[0] + 8].try_into().unwrap());
            let word = word & !LOW | unwritten.get();
            p[0][at[0]..at[0] + 8].copy_from_slice(&word.to_le_bytes());
        })
        .unwrap();
}

#[test]
fn a_blame_through_a_stage_changed_above_the_blamed_page_abandons_the_stage_and_judges_again() {
    let scratch = Scratch::new("heap-dir", "blame-abandons");
    let pager = pager(&scratch);
    let root = space(&pager, 0).root();
    let map = pager.allocate(1, PageKind::VisibilityMap, 7).unwrap();
    let rank = Rank::Dir {
        level: Level::Root,
        pid: root,
    };
    let stored = pager.read(root).unwrap().to_vec();
    let mut repaired = stored.clone();
    repaired[CONTENTS] ^= 1;
    let unchanged = pager.read(map).unwrap().to_vec();
    let frame = PageError {
        pid: root,
        damage: Damage::Shape(Shape::Frame),
    };
    let cases = [
        (
            "the root changed before its latch",
            repaired,
            Refused::Gone,
            None,
        ),
        (
            "the root still out of shape",
            stored,
            Refused::Page(frame),
            Some(frame.damage),
        ),
    ];
    for (what, judged, expected, recorded) in cases {
        let mut stage = Stage::new();
        stage.page(&pager, Rank::Vm(map)).unwrap()[CONTENTS] ^= 1;
        let blame = Blame::new(rank, Shape::Frame, Holds::Is(judged));
        assert_eq!(Some(expected), blame.refuse(&mut stage, &pager), "{what}");
        assert!(!stage.holds(map), "{what}: the stage was abandoned");
        drop(stage);
        assert_eq!(unchanged, pager.read(map).unwrap().to_vec(), "{what}");
        assert_eq!(recorded, pager.damaged().get(&root).copied(), "{what}");
    }
    pager.close();
}

#[test]
fn a_page_named_twice_whose_first_entry_changed_before_the_judgement_records_nothing() {
    let scratch = Scratch::new("heap-dir", "twice-changed");
    let pager = pager(&scratch);
    let s = space(&pager, 3);
    let owned = s.owned(&pager).unwrap();
    let (first, second, pages) = (owned[1], owned[2], &owned[3..]);
    let twice = pages[0];
    pager
        .update(&[second], |p| set_word(p[0], 0, twice, 0, false))
        .unwrap();
    let blame = || {
        let holds = Holds::Twice {
            page: twice,
            at: 0,
            first,
            first_at: 0,
        };
        Blame::new(Rank::dir(0, second), Shape::Frame, holds)
    };
    pager
        .update(&[first], |p| set_word(p[0], 0, pages[1], 0, false))
        .unwrap();
    assert_eq!(None, blame().refuse(&mut Stage::new(), &pager));
    assert_eq!(BTreeMap::new(), pager.damaged());
    assert!(!pager.is_quarantined(Quarantine::Database));
    assert!(!pager.is_quarantined(Quarantine::Heap(7)));
    pager
        .update(&[first], |p| set_word(p[0], 0, twice, 0, false))
        .unwrap();
    let frame = PageError {
        pid: second,
        damage: Damage::Shape(Shape::Frame),
    };
    assert_eq!(
        Some(Refused::Page(frame)),
        blame().refuse(&mut Stage::new(), &pager)
    );
    assert_eq!(BTreeMap::from([(second, frame.damage)]), pager.damaged());
    pager.close();
}

#[test]
fn a_page_named_twice_by_one_leaf_is_judged_under_that_leafs_latch() {
    let scratch = Scratch::new("heap-dir", "twice-one-leaf");
    let pager = pager(&scratch);
    let s = space(&pager, 2);
    let owned = s.owned(&pager).unwrap();
    let [leaf, twice, other] = owned[..] else {
        panic!("a root leaf over two pages: {owned:?}");
    };
    let blame = || {
        let holds = Holds::Twice {
            page: twice,
            at: 1,
            first: leaf,
            first_at: 0,
        };
        let rank = Rank::Dir {
            level: Level::Root,
            pid: leaf,
        };
        Blame::new(rank, Shape::Frame, holds)
    };
    pager
        .update(&[leaf], |p| set_word(p[0], 1, twice, 0, false))
        .unwrap();
    pager
        .update(&[leaf], |p| set_word(p[0], 0, other, 0, false))
        .unwrap();
    assert_eq!(None, blame().refuse(&mut Stage::new(), &pager));
    assert_eq!(BTreeMap::new(), pager.damaged());
    pager
        .update(&[leaf], |p| set_word(p[0], 0, twice, 0, false))
        .unwrap();
    let frame = PageError {
        pid: leaf,
        damage: Damage::Shape(Shape::Frame),
    };
    assert_eq!(
        Some(Refused::Page(frame)),
        blame().refuse(&mut Stage::new(), &pager)
    );
    assert_eq!(BTreeMap::from([(leaf, frame.damage)]), pager.damaged());
    pager.close();
}

#[test]
fn a_blame_of_a_page_the_stage_holds_refuses_it_under_that_latch_only_while_unchanged() {
    let scratch = Scratch::new("heap-dir", "blame-held");
    let pager = pager(&scratch);
    let held = space(&pager, 0).root();
    let other = space(&pager, 0).root();
    let rank = Rank::dir(0, held);
    let stored = pager.read(held).unwrap().to_vec();
    let mut changed = stored.clone();
    changed[CONTENTS] ^= 1;
    let blame = |judged: &[u8]| Blame::new(rank, Shape::Frame, Holds::Is(judged.to_vec()));
    let mut stage = Stage::new();
    stage.page(&pager, Rank::Store(other)).unwrap();
    assert_eq!(None, blame(&changed).refuse(&mut stage, &pager), "not held");
    assert!(
        stage.holds(other),
        "a whole stage keeps its latches below the blamed page"
    );
    assert_eq!(BTreeMap::new(), pager.damaged());
    drop(stage);
    let mut stage = Stage::new();
    stage.page(&pager, rank).unwrap()[CONTENTS] ^= 1;
    assert_eq!(
        Some(Refused::Gone),
        blame(&changed).refuse(&mut stage, &pager),
        "held changed, back in shape under its latch"
    );
    assert!(!stage.holds(held));
    drop(stage);
    assert_eq!(stored, pager.read(held).unwrap().to_vec());
    assert_eq!(BTreeMap::new(), pager.damaged());
    let mut stage = Stage::new();
    stage.page(&pager, rank).unwrap();
    let frame = PageError {
        pid: held,
        damage: Damage::Shape(Shape::Frame),
    };
    assert_eq!(
        Some(Refused::Page(frame)),
        blame(&changed).refuse(&mut stage, &pager),
        "held unchanged: refused under the stage's latch without judging again"
    );
    assert!(!stage.holds(held));
    assert_eq!(BTreeMap::from([(held, frame.damage)]), pager.damaged());
    pager.close();
}

fn refused<T>(pid: Pid, shape: Shape) -> Result<T, PageError> {
    Err(PageError {
        pid,
        damage: Damage::Shape(shape),
    })
}

fn shaped(pid: Pid, shape: Shape) -> Finding {
    Finding {
        pid,
        problem: Problem::Damaged(Damage::Shape(shape)),
    }
}

#[test]
fn a_directory_page_out_of_shape_stops_a_holder_walk_and_refuses_the_page_naming_it() {
    let scratch = Scratch::new("heap-dir", "shape");
    let pager = pager(&scratch);
    let s = space(&pager, 0);
    put_u16(&pager, s.root(), LEVEL, 32);
    let got = s.append(&pager, s.root(), Arrangement::Slotted);
    assert_eq!(
        refused(s.root(), Shape::Frame),
        got,
        "an empty root at level 32 of capacity 2"
    );
    let wide = max_fanout(pager.page_size()) + 1;
    let all = [0, 1, 2, 3, 4, 5];
    let cases: [(&str, &[usize], usize, u16, usize); 5] = [
        ("a capacity past the fanout", &all, CAPACITY, wide, 0),
        ("more entries than its capacity", &[5], COUNT, 3, 4),
        ("a level not one below its parent's", &[4], LEVEL, 0, 0),
        ("a capacity not its parent's", &[4], CAPACITY, 3, 0),
        ("a root level no file needs", &[0], LEVEL, u16::MAX, 0),
    ];
    for (what, at, offset, value, blamed) in cases {
        let s = space(&pager, 5);
        let owned = s.owned(&pager).unwrap();
        assert_eq!(
            11,
            owned.len(),
            "{what}: six directory pages, the root at level 2"
        );
        let nodes = &owned[..6];
        assert_eq!(5, s.pages(&pager).unwrap().len(), "{what}");
        for &i in at {
            put_u16(&pager, nodes[i], offset, value);
        }
        let damaged = pager.damaged();
        assert!(matches!(s.held(&pager), Err(Stopped::Shape)), "{what}");
        assert_eq!(damaged, pager.damaged(), "{what}: the walk recorded damage");
        let got = s.append(&pager, s.root(), Arrangement::Slotted);
        assert_eq!(refused(nodes[blamed], Shape::Frame), got, "{what}");
    }
    pager.close();
}

#[test]
fn an_inner_entry_naming_a_staged_page_refuses_its_directory_page_and_keeps_the_stage() {
    let scratch = Scratch::new("heap-dir", "staged");
    let pager = pager(&scratch);
    let s = space(&pager, 3);
    let (root, last) = (s.root(), s.pages(&pager).unwrap()[2]);
    let (_, category) = entry(&pager.read(root).unwrap(), 1);
    pager
        .update(&[root], |p| set_word(p[0], 1, last, category, false))
        .unwrap();
    let mut stage = Stage::new();
    let end = pager.page_size() - 1;
    stage.page(&pager, Rank::Heap(last)).unwrap()[end] = 9;
    let got = s.reflect(&mut stage, &pager, last, Fit::Category).map(drop);
    assert_eq!(refused(root, Shape::Kind).map_err(Refused::Page), got);
    assert_eq!(9, stage.read(&pager, Rank::Heap(last)).unwrap()[end]);
    drop(stage);
    pager.close();
}

#[test]
fn vacating_a_page_reads_no_directory_page_ranked_before_the_level_0_page_it_latched() {
    let scratch = Scratch::new("heap-dir", "vacate");
    let pager = pager(&scratch);
    let s = space(&pager, 3);
    let pages = s.pages(&pager).unwrap();
    assert_eq!(1, level(&pager.read(s.root()).unwrap()), "two levels");
    let mut stage = Stage::new();
    stage.page(&pager, Rank::Heap(pages[1])).unwrap();
    let above = s.vacate(&mut stage, &pager, pages[1], 1).unwrap();
    stage.commit(&pager).unwrap();
    above.settle(&pager).unwrap();
    assert_eq!(vec![pages[0], pages[2]], s.pages(&pager).unwrap());
    pager.close();
}

#[test]
fn a_directory_page_named_twice_refuses_the_page_naming_it_again_and_keeps_the_named_page() {
    let scratch = Scratch::new("heap-dir", "twice");
    let pager = pager(&scratch);
    let s = space(&pager, 4);
    let root = pager.read(s.root()).unwrap().to_vec();
    assert_eq!(
        (1, 2),
        (level(&root), super::count(&root)),
        "a root over two leaves"
    );
    let first = entry(&root, 0).0;
    pager
        .update(&[s.root()], |p| set_word(p[0], 1, first, 0, false))
        .unwrap();
    assert!(matches!(s.held(&pager), Err(Stopped::Shape)));
    assert!(pager.damaged().is_empty(), "{:?}", pager.damaged());
    assert_eq!(refused(s.root(), Shape::Frame), s.pages(&pager));
    assert_eq!(
        BTreeMap::from([(s.root(), Damage::Shape(Shape::Frame))]),
        pager.damaged()
    );
    pager.close();
}

#[test]
fn a_space_opened_at_page_zero_reads_nothing_and_takes_no_page() {
    let scratch = Scratch::new("heap-dir", "placeholder");
    let pager = pager(&scratch);
    let large = LargeStore::open(0, Pid::from_raw(0));
    let row = vec![FieldType::Scalar(Scalar::I64)];
    let heap = Heap::open(&pager, 9, Pid::from_raw(0), row, large).unwrap();
    assert!(matches!(large.held_pages(&pager).as_deref(), Ok([])));
    assert!(matches!(heap.held_pages(&pager).as_deref(), Ok([])));
    assert_eq!(Ok(Vec::new()), heap.owned_pages(&pager));
    assert_eq!(Ok(Vec::new()), large.owned_pages(&pager));
    assert_eq!(Vec::<Finding>::new(), verify_store(&pager, &heap).findings);
    let insert = heap.insert(&pager, Xid::from_raw(1), &[Value::I64(1)]);
    assert_eq!(Err(Error::NoDirectory), insert.map(drop));
    let s = Space::open(9, Pid::from_raw(0));
    assert_eq!(Ok(None), s.find(&pager, 1, Arrangement::Slotted));
    assert_eq!(Ok(false), s.names(&pager, 0, Pid::from_raw(5), None));
    assert_eq!(Ok(Vec::new()), s.touched(&pager));
    assert_eq!(Ok(()), s.settle(&pager));
    assert!(pager.damaged().is_empty(), "{:?}", pager.damaged());
    pager.close();
}

#[test]
fn a_map_pointer_out_of_shape_stops_a_holder_walk_and_another_heaps_damage_marks_that_heap() {
    let scratch = Scratch::new("heap-dir", "map-shape");
    let pager = pager(&scratch);
    let (a, _) = heap_over_two_leaves(&pager, 7);
    let (b, b_map) = heap_over_two_leaves(&pager, 8);
    let damaged = pager.damaged();
    let cases = [
        ("its own directory root", a.root()),
        ("another heap's directory root", b.root()),
        ("another heap's map root", b_map[1]),
    ];
    for (what, named) in cases {
        set_map(&pager, a.root(), named);
        let held = a.held_pages(&pager);
        assert!(matches!(held, Err(Stopped::Shape)), "{what}: {held:?}");
        assert_eq!(damaged, pager.damaged(), "{what}: the walk recorded damage");
    }
    let e = pager.plant_damage(b_map[3], Damage::Checksum);
    assert_eq!(b_map[3], e.pid);
    let heap = |id| Holder::Relation {
        object: Quarantine::Heap(id),
        engine_module: false,
    };
    let holders = pager.holders_of(b_map[3], Phase::Opening, |h| {
        h.walk(heap(7), || a.held_pages(&pager));
        h.walk(heap(8), || b.held_pages(&pager));
    });
    assert_eq!(Some(BTreeSet::from([heap(8)])), holders);
    assert_eq!(
        vec![shaped(a.root(), Shape::Owner)],
        verify_store(&pager, &a).findings,
        "a map root of another heap"
    );
    pager.close();
}

/// Returns what `f` returns on a thread of `rt`.
fn on_thread<T: Send + 'static>(rt: &OsRuntime, f: impl FnOnce() -> T + Send + 'static) -> T {
    let (sent, got) = mpsc::channel();
    rt.spawn("walk", move || sent.send(f()).unwrap());
    got.recv().expect("the walk returns")
}

#[test]
fn a_map_root_naming_itself_in_child_slot_0_stops_each_walk_within_a_bound() {
    let scratch = Scratch::new("heap-dir", "map-cycle");
    let rt = OsRuntime::new(scratch.path(), Backend::Pool { threads: 1 });
    let pager = Arc::new(Pager::create(rt.clone(), &Options::new("dir.adt")).unwrap());
    let slot_0 = CONTENTS + 8;
    let mut heaps = Vec::new();
    for id in [7, 8, 9, 10] {
        let (heap, map) = heap_over_two_leaves(&pager, id);
        let named = map[1].get().to_le_bytes();
        pager
            .update(&[map[1]], |p| {
                p[0][slot_0..slot_0 + 8].copy_from_slice(&named);
            })
            .unwrap();
        heaps.push((Arc::new(heap), map[1]));
    }
    let (p, h) = (pager.clone(), heaps[0].0.clone());
    let held = on_thread(&rt, move || h.held_pages(&p));
    assert!(matches!(held, Err(Stopped::Shape)), "{held:?}");
    let (p, h) = (pager.clone(), heaps[0].0.clone());
    assert_eq!(
        refused(heaps[0].1, Shape::Frame),
        on_thread(&rt, move || h.owned_pages(&p))
    );
    let (p, h) = (pager.clone(), heaps[1].0.clone());
    assert_eq!(
        vec![shaped(heaps[1].1, Shape::Frame)],
        on_thread(&rt, move || verify_store(&p, &h).findings)
    );
    let (p, h) = (pager.clone(), heaps[2].0.clone());
    let visible = on_thread(&rt, move || h.all_visible(&p, Pid::from_raw(5)));
    assert_eq!(refused(heaps[2].1, Shape::Frame), visible);
    let (p, (id, root)) = (pager, (heaps[3].0.id().get(), heaps[3].1));
    let named_by = heaps[3].0.root();
    let extended = on_thread(&rt, move || {
        Vm::open(root, id, named_by).extend(&p, Pid::from_raw(5))
    });
    assert_eq!(refused(root, Shape::Frame).map_err(Refused::Page), extended);
}

#[test]
fn an_all_zero_page_an_entry_names_stops_a_holder_walk_and_refuses_the_page_naming_it() {
    let scratch = Scratch::new("heap-dir", "zero");
    let pager = pager(&scratch);
    let s = space(&pager, 3);
    let owned = s.owned(&pager).unwrap();
    assert_eq!(
        6,
        owned.len(),
        "a root at level 1, two leaves and three pages"
    );
    redirect(&pager, s.root(), owned[2], Pid::from_raw(1 << 20));
    let damaged = pager.damaged();
    assert!(
        matches!(s.held(&pager), Err(Stopped::Shape)),
        "a directory leaf"
    );
    assert_eq!(damaged, pager.damaged(), "the walk recorded damage");
    assert_eq!(refused(s.root(), Shape::Blank), s.pages(&pager));

    let s = space(&pager, 1);
    let page = s.pages(&pager).unwrap()[0];
    redirect(&pager, s.root(), page, Pid::from_raw((1 << 20) + 1));
    assert_eq!(
        refused(s.root(), Shape::Blank),
        s.find(&pager, 1, Arrangement::Slotted)
    );

    for (what, at, blamed) in [("a map leaf", 3, 1), ("a map root", 1, 0)] {
        let (heap, map) = heap_over_two_leaves(&pager, 20 + at as u32);
        redirect(
            &pager,
            map[blamed],
            map[at],
            Pid::from_raw((1 << 20) + 2 + at as u64),
        );
        let damaged = pager.damaged();
        let held = heap.held_pages(&pager);
        assert!(matches!(held, Err(Stopped::Shape)), "{what}: {held:?}");
        assert_eq!(damaged, pager.damaged(), "{what}: the walk recorded damage");
        assert_eq!(
            refused(map[blamed], Shape::Blank),
            heap.owned_pages(&pager),
            "{what}"
        );
    }
    pager.close();
}

#[test]
fn a_search_meeting_an_entry_that_names_a_map_page_holds_no_latch_a_map_writer_waits_on() {
    let scratch = Scratch::new("heap-dir", "latch-order");
    let rt = OsRuntime::new(scratch.path(), Backend::Pool { threads: 1 });
    let pager = Arc::new(Pager::create(rt.clone(), &Options::new("dir.adt")).unwrap());
    let s = space(&pager, 1);
    let (leaf, vm) = (
        s.root(),
        pager.allocate(1, PageKind::VisibilityMap, 7).unwrap(),
    );
    let (_, category) = entry(&pager.read(leaf).unwrap(), 0);
    pager
        .update(&[leaf], |p| set_word(p[0], 0, vm, category, false))
        .unwrap();
    let held = pager.exclusive(vm).unwrap();
    let (found, answer) = mpsc::channel();
    let p = pager.clone();
    rt.spawn("search", move || {
        found.send(s.find(&p, 1, Arrangement::Slotted)).unwrap();
    });
    std::thread::sleep(Duration::from_millis(200));
    let (latched, leaf_held) = mpsc::channel();
    let p = pager.clone();
    rt.spawn("map writer", move || {
        let g = p.exclusive(leaf).unwrap();
        latched.send(()).unwrap();
        std::thread::sleep(Duration::from_millis(300));
        drop(p.exclusive(vm).unwrap());
        drop(g);
    });
    leaf_held.recv().unwrap();
    drop(held);
    assert_eq!(refused(leaf, Shape::Kind), answer.recv().unwrap());
}

#[test]
fn a_map_pointer_naming_the_page_prune_holds_refuses_the_directory_root_within_a_bound() {
    let scratch = Scratch::new("heap-dir", "prune-latch");
    let rt = OsRuntime::new(scratch.path(), Backend::Pool { threads: 1 });
    let pager = Arc::new(Pager::create(rt.clone(), &Options::new("dir.adt")).unwrap());
    let (heap, _) = heap_over_two_leaves(&pager, 7);
    let page = Pid::from_raw(
        heap.insert(&pager, Xid::from_raw(1), &[Value::I64(1)])
            .unwrap()
            .page(),
    );
    let root = heap.root();
    set_map(&pager, root, page);
    let p = pager;
    let keep = |_: &_| Ok(Fate::Keep);
    let pruned = on_thread(&rt, move || {
        heap.prune(&p, page, keep, &[], false).map(drop)
    });
    assert_eq!(refused(root, Shape::Kind).map_err(Refused::Page), pruned);
}

#[test]
fn a_refusal_rechecks_an_entry_whose_leaf_changed_under_its_check() {
    for restored in [false, true] {
        let scratch = Scratch::new("heap-dir", "recheck");
        let rt = OsRuntime::new(scratch.path(), Backend::Pool { threads: 1 });
        let pager = Arc::new(Pager::create(rt.clone(), &Options::new("dir.adt")).unwrap());
        let s = space(&pager, 1);
        let leaf = s.root();
        let (page, category) = entry(&pager.read(leaf).unwrap(), 0);
        let vm = pager.allocate(1, PageKind::VisibilityMap, 7).unwrap();
        pager
            .update(&[leaf], |p| set_word(p[0], 0, vm, category, false))
            .unwrap();
        let held = pager.exclusive(vm).unwrap();
        let (sent, answer) = mpsc::channel();
        let p = pager.clone();
        rt.spawn("refusal", move || {
            sent.send(s.refuse_misnamed(&p, vm)).unwrap();
        });
        std::thread::sleep(Duration::from_millis(200));
        let now = if restored { page } else { vm };
        pager
            .update(&[leaf], |p| set_word(p[0], 0, now, category, true))
            .unwrap();
        drop(held);
        let want = if restored {
            Ok(false)
        } else {
            refused(leaf, Shape::Kind)
        };
        assert_eq!(want, answer.recv().unwrap(), "{restored}");
    }
}

#[test]
fn a_refusal_takes_the_position_from_the_path_past_a_short_leaf() {
    let scratch = Scratch::new("heap-dir", "short-leaf");
    let pager = pager(&scratch);
    let s = space(&pager, 4);
    let root = pager.read(s.root()).unwrap().to_vec();
    let (first, second) = (entry(&root, 0).0, entry(&root, 1).0);
    let named = entry(&pager.read(second).unwrap(), 0).0;
    assert_eq!(s.pages(&pager).unwrap()[2], named);
    put_u16(&pager, first, COUNT, 1);
    put_u16(&pager, named, 14, PageKind::HeapFixed as u16);
    assert!(HeapPage::any(&pager.read(named).unwrap()).is_none());
    assert_eq!(
        refused(named, Shape::Frame),
        s.refuse_misnamed(&pager, named)
    );
}

#[test]
fn a_root_entry_past_the_last_position_refuses_the_root_within_a_bound() {
    let scratch = Scratch::new("heap-dir", "past-positions");
    let rt = OsRuntime::new(scratch.path(), Backend::Pool { threads: 1 });
    let mut options = Options::new("dir.adt");
    options.page_size = 32768;
    let pager = Arc::new(Pager::create(rt.clone(), &options).unwrap());
    let s = empty(&pager, 2048);
    s.append(&pager, s.root(), Arrangement::Slotted).unwrap();
    let data = s.pages(&pager).unwrap()[0];
    let fresh = || pager.allocate(1, PageKind::FreeSpaceMap, 7).unwrap();
    let (inner, leaf, empty) = (fresh(), fresh(), fresh());
    let node = |pid, level: u16, entries: &[Pid]| {
        let n = u16::try_from(entries.len()).unwrap();
        for (at, v) in [(LEVEL, level), (CAPACITY, 2048), (COUNT, n)] {
            put_u16(&pager, pid, at, v);
        }
        pager
            .update(&[pid], |p| {
                entries
                    .iter()
                    .enumerate()
                    .for_each(|(i, &e)| set_word(p[0], i, e, 0, false));
            })
            .unwrap();
    };
    node(leaf, 0, &[data]);
    node(inner, 1, &[leaf]);
    node(empty, 1, &[]);
    let mut root = vec![empty; 1025];
    (root[0], root[1024]) = (inner, inner);
    node(s.root(), 2, &root);
    let p = pager.clone();
    assert_eq!(
        refused(s.root(), Shape::Frame),
        on_thread(&rt, move || s.pages(&p))
    );
}

/// Push `path::function` for each function under `dir` that records damage or builds a
/// `Damage`, skipping the storage layer, test files and `tests` directories.
fn damage_sites(src: &std::path::Path, dir: &std::path::Path, out: &mut BTreeSet<String>) {
    for e in std::fs::read_dir(dir).expect("a source directory is readable") {
        let path = e.expect("a directory entry").path();
        let at = path
            .strip_prefix(src)
            .unwrap()
            .to_string_lossy()
            .into_owned();
        if path.is_dir() {
            if at != "storage" && path.file_name() != Some("tests".as_ref()) {
                damage_sites(src, &path, out);
            }
            continue;
        }
        if at.ends_with("tests.rs") {
            continue;
        }
        let text = std::fs::read_to_string(&path).expect("a source is readable");
        let mut function = String::new();
        for line in text.lines() {
            if let Some((_, rest)) = line.split_once("fn ") {
                let name = rest
                    .split(|c: char| !c.is_alphanumeric() && c != '_')
                    .next();
                function = name.unwrap_or_default().to_owned();
            }
            let builds = ["(", "damage: "].iter().any(|before| {
                [
                    "Damage::",
                    "storage::Damage::",
                    "crate::storage::Damage::",
                    "adtb_store::storage::Damage::",
                ]
                .iter()
                .any(|d| line.contains(&format!("{before}{d}")))
            });
            if line.contains(".damage(") || builds {
                out.insert(format!("{at}::{function}"));
            }
        }
    }
}

#[test]
fn damage_is_recorded_outside_storage_only_by_these_functions() {
    let crates = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    let mut found = BTreeSet::new();
    for engine in ["adtb", "adtb-exec", "adtb-heap", "adtb-store"] {
        let src = crates.join(engine).join("src");
        damage_sites(&src, &src, &mut found);
    }
    let expected = [
        "api/error.rs::a_damaged_page_met_writing_catalog_rows_is_a_storage_failure",
        "faults/armed.rs::injected",
        "mvcc/clog.rs::unresolved",
        "write/verify.rs::every_other_problem_is_a_finding",
    ];
    assert_eq!(BTreeSet::from(expected.map(String::from)), found);
}

type MapRead = fn(&Vm, &Pager<OsRuntime>) -> Result<(), Refused>;

const MAP_READS: [(&str, MapRead); 3] = [
    ("get", |m, p| {
        m.get(&mut Stage::new(), p, Pid::from_raw(5)).map(drop)
    }),
    ("marked", |m, p| m.marked(p).map(drop)),
    ("extend", |m, p| {
        m.extend(p, Pid::from_raw(vm::reach(p.page_size(), 1)))
    }),
];

#[test]
fn a_map_root_another_heap_now_owns_is_refused_at_the_directory_root_naming_it() {
    for (what, read) in MAP_READS {
        let scratch = Scratch::new("heap-dir", &format!("map-root-foreign-{what}"));
        let pager = pager(&scratch);
        let (a, a_map) = heap_over_two_leaves(&pager, 7);
        let (_, b_map) = heap_over_two_leaves(&pager, 8);
        let map = Space::open(7, a.root()).vm(&mut Stage::new(), &pager);
        let map = Vm::open(map.unwrap().unwrap(), 7, a.root());
        let b_root = pager.read(b_map[1]).unwrap().to_vec();
        pager
            .update(&[a_map[1]], |p| {
                p[0][storage::FIRST_EDITABLE..].copy_from_slice(&b_root[storage::FIRST_EDITABLE..]);
            })
            .unwrap();
        assert_eq!(
            refused(a.root(), Shape::Owner).map_err(Refused::Page),
            read(&map, &pager),
            "{what}"
        );
        pager.close();
    }
}

#[test]
fn a_held_map_whose_misshapen_root_its_directory_root_no_longer_names_fails_as_gone() {
    for (what, read) in MAP_READS {
        let scratch = Scratch::new("heap-dir", &format!("map-root-unnamed-{what}"));
        let pager = pager(&scratch);
        let (_, a_map) = heap_over_two_leaves(&pager, 7);
        let (b, b_map) = heap_over_two_leaves(&pager, 8);
        let held = Vm::open(a_map[1], 7, b.root());
        let b_root = pager.read(b_map[1]).unwrap().to_vec();
        pager
            .update(&[a_map[1]], |p| {
                p[0][storage::FIRST_EDITABLE..].copy_from_slice(&b_root[storage::FIRST_EDITABLE..]);
            })
            .unwrap();
        assert_eq!(Err(Refused::Gone), read(&held, &pager), "{what}");
        pager.close();
    }
}
