use std::collections::BTreeMap;
use std::fmt::Debug;

use adtb_sys::os::{Backend, Faults, OsRuntime};
use adtb_testkit::scratch::Scratch;

use adtb_store::storage::{Damage, HEADER_LEN, Options, PageError, PageKind, Pager, Shape};

use super::{BLOCK, Counter, CounterError, Sequences};

struct Fixture {
    rt: OsRuntime,
    pager: Pager<OsRuntime>,
    seqs: Sequences,
    scratch: Scratch,
}

impl Fixture {
    fn new(name: &str) -> Self {
        let scratch = Scratch::new("sequence-regressions", name);
        let rt = OsRuntime::with_faults(
            scratch.path(),
            Backend::Pool { threads: 1 },
            Faults::none(4096),
        );
        let pager = Pager::create(rt.clone(), &Self::options()).expect("create pager");
        let pid = Sequences::create(&pager).expect("create sequences");
        let seqs = Sequences::open(&pager, pid).expect("open sequences");
        Self {
            rt,
            pager,
            seqs,
            scratch,
        }
    }

    fn options() -> Options {
        Options {
            pool_frames: 16,
            max_pages: 1024,
            ..Options::new("sequence.adt")
        }
    }

    fn full(name: &str) -> Self {
        let mut f = Self::new(name);
        let room = (f.pager.page_size() - HEADER_LEN - 4) / 12;
        f.seqs.counters = (0..u32::try_from(room).expect("counter slots fit u32"))
            .map(|id| {
                (
                    id,
                    Counter {
                        next: 1,
                        reserved: 1 + BLOCK,
                    },
                )
            })
            .collect::<BTreeMap<_, _>>();
        f.seqs.persist(&f.pager).expect("fill durable counter page");
        f
    }

    fn crash(self) -> Self {
        let Self {
            rt,
            pager,
            seqs,
            scratch,
        } = self;
        let root = seqs.root();
        rt.crash();
        drop(pager);
        drop(rt);
        let rt = OsRuntime::with_faults(
            scratch.path(),
            Backend::Pool { threads: 1 },
            Faults::none(4096),
        );
        let (pager, opening) = Pager::open(rt.clone(), &Self::options()).expect("recover pager");
        let recovery = opening.recovery().cloned().expect("the open recovered");
        assert!(
            recovery.applied > 0,
            "recovery replays the forced reservation log"
        );
        assert!(recovery.damaged.is_empty(), "{recovery:?}");
        let seqs = Sequences::open(&pager, root).expect("open recovered sequences");
        Self {
            rt,
            pager,
            seqs,
            scratch,
        }
    }

    fn bytes(&self) -> Vec<u8> {
        self.pager
            .read(self.seqs.root())
            .expect("counter page")
            .to_vec()
    }
}

fn refused<T: Debug + PartialEq>(result: Result<T, CounterError>, room: usize) {
    assert_eq!(Err(CounterError::Full(room)), result);
}

/// A refused op of a counter the full page has no slot for.
type RefusedOp = fn(&mut Sequences, &Pager<OsRuntime>, u32) -> Result<(), CounterError>;

/// A draw or an advance of a counter the full page has no slot for is refused, changes neither
/// the cached nor the persisted counters however often retried, and is refused again after a
/// crash, while the counters that fit keep reserving past what they handed out.
#[test]
fn a_refused_draw_or_advance_cannot_leave_an_unpersisted_reservation_on_retry() {
    let ops: [(&str, RefusedOp); 2] = [
        ("draw", |s, p, id| s.draw(p, id, 1).map(drop)),
        ("advance", |s, p, id| s.advance(p, id, 7)),
    ];
    for (name, op) in ops {
        let mut f = Fixture::full(name);
        let extra = u32::try_from(f.seqs.counters.len()).unwrap();
        let before = f.seqs.counters.clone();
        let bytes = f.bytes();
        let room = f.seqs.counters.len();
        for _ in 0..3 {
            refused(op(&mut f.seqs, &f.pager, extra), room);
            assert_eq!(before, f.seqs.counters, "{name}");
            assert_eq!(bytes, f.bytes(), "{name}");
        }
        f.seqs.advance(&f.pager, 0, 100).unwrap();
        f = f.crash();
        assert!(!f.seqs.counters.contains_key(&extra), "{name}");
        refused(op(&mut f.seqs, &f.pager, extra), room);
        assert!(f.seqs.draw(&f.pager, 0, 1).unwrap() > 100, "{name}");
        f.pager.close();
    }
}

#[test]
fn drawing_within_a_reservation_does_not_force_another_log_record() {
    let mut f = Fixture::new("reservation");
    assert_eq!(1, f.seqs.draw(&f.pager, 0, 1).unwrap());
    let durable = f.pager.durable();
    let bytes = f.bytes();
    for value in 2..=BLOCK {
        assert_eq!(value, f.seqs.draw(&f.pager, 0, 1).unwrap());
        assert_eq!(durable, f.pager.durable());
        assert_eq!(bytes, f.bytes());
    }
    assert_eq!(BLOCK + 1, f.seqs.draw(&f.pager, 0, 1).unwrap());
    assert!(f.pager.durable() > durable);
    for _ in 0..2 {
        let reserved = f.seqs.counter(0).reserved;
        f = f.crash();
        assert!(f.seqs.draw(&f.pager, 0, 1).unwrap() >= reserved);
    }
    f.pager.close();
}

#[test]
fn damaged_counter_page_refuses_retries_without_advancing_cached_reservations() {
    let mut f = Fixture::new("page-error");
    assert_eq!(1, f.seqs.draw(&f.pager, 0, 1).unwrap());
    let before = f.seqs.counters.clone();
    for _ in 0..32 {
        f.pager.allocate(1, PageKind::Catalog, 0).unwrap();
    }
    f.rt.set_faults(Faults {
        latent_p: 1.0,
        ..Faults::none(4096)
    });
    let Err(page) = f.pager.read(f.seqs.root()) else {
        panic!("the evicted counter page must suffer the injected read fault");
    };
    assert_eq!(Damage::Unreadable, page.damage);
    f.rt.set_faults(Faults::none(4096));
    for id in [0, 1] {
        for _ in 0..2 {
            let draw = f.seqs.draw(&f.pager, id, 100);
            assert_eq!(Err(CounterError::Page(page)), draw);
            assert_eq!(before, f.seqs.counters);
            let advance = f.seqs.advance(&f.pager, id, 100);
            assert_eq!(Err(CounterError::Page(page)), advance);
            assert_eq!(before, f.seqs.counters);
        }
    }
    f.pager.close();
}

#[test]
fn a_counter_page_whose_count_runs_past_it_is_refused_as_out_of_frame() {
    let f = Fixture::new("count-past-page");
    let pid = f.seqs.root();
    f.pager
        .update(&[pid], |p| p[0][HEADER_LEN..][..4].fill(0xff))
        .unwrap();
    let refused = PageError {
        pid,
        damage: Damage::Shape(Shape::Frame),
    };
    assert_eq!(
        Err(refused),
        Sequences::open(&f.pager, pid).map(|s| s.counters)
    );
}
