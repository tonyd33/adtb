use std::collections::BTreeSet;

use adtb_sim::{Config, Sim};
use adtb_testkit::process;

use super::{Lived, PAGES};
use crate::storage::{Damage, Finding, Holder, Life, Lsn, Options, Pager, Position};

fn life(n: u64) -> Life {
    Life::from_le_bytes(n.to_le_bytes())
}

/// Contract: a list out of room forgets the lives of its oldest page and takes no more pages, and
/// a life it forgot is told from one that is not the file's.
///
/// Space: a list filled up to its last entry, then four opens.
#[test]
fn a_full_list_forgets_its_oldest_lives_and_grows_no_more() {
    let options = Options {
        page_size: 4096,
        ..Options::new("f")
    };
    // An entry is 32 bytes, after a page header of 24 and three words.
    let room = (4096 - 24 - 24) / 32;
    let old = |n: u64| Lived {
        life: life(n),
        epoch: 0,
        start: Lsn::from_raw(n * 10),
        end: Lsn::from_raw(n * 10 + 10),
    };
    let before = Vec::from_iter((1..(PAGES * room) as u64).map(old));
    let mut sim = Sim::new(1, Config::default());
    let first = process::run(&mut sim, |rt| {
        let pager = Pager::create(rt, &options).unwrap();
        let source = Options {
            page_size: 4096,
            ..Options::new("source")
        };
        let source = Pager::create(pager.rt().clone(), &source).unwrap();
        source.lives().lock(source.rt()).lived = before;
        pager.continue_lives(&source).unwrap();
        source.close();
        let at = |n: u64, lsn: u64| Position {
            epoch: 0,
            lsn: Lsn::from_raw(lsn),
            life: life(n),
        };
        assert_eq!(Some(true), pager.on_history(at(1, 15)));
        assert_eq!(Some(false), pager.on_history(at(1, 25)));
        let elsewhere = Position {
            epoch: 1,
            ..at(1, 15)
        };
        assert_eq!(Some(false), pager.on_history(elsewhere));
        assert_eq!(Some(false), pager.on_history(at(1 << 40, 15)));
        let own = pager.position(Lsn::from_raw(1));
        pager.close();
        own
    });
    let mut pages = BTreeSet::new();
    for open in 1..=4 {
        process::run(&mut sim, |rt| {
            let (pager, _) = Pager::open(rt, &options).unwrap();
            pages.insert(pager.lives().lock(pager.rt()).pages.clone().len());
            let reach = |n: usize| {
                pager.on_history(Position {
                    epoch: 0,
                    lsn: Lsn::from_raw(n as u64 * 10 + 5),
                    life: life(n as u64),
                })
            };
            assert_eq!(None, reach(1), "open {open}");
            assert_eq!(None, reach(room), "open {open}");
            assert_eq!(Some(true), reach(room + 1), "open {open}");
            assert_eq!(Some(true), pager.on_history(first));
            assert_eq!(
                Vec::<Finding>::new(),
                pager.verify().findings,
                "open {open}"
            );
            pager.close();
        });
    }
    assert_eq!(BTreeSet::from([PAGES]), pages);
}

/// Contract: a damaged page of the list forgets lives, stays a finding and marks nothing, and the
/// opens after it list theirs.
///
/// Space: the one page of the list damaged between opens, then three opens.
#[test]
fn a_damaged_page_of_the_list_forgets_its_lives_and_marks_nothing() {
    let options = Options {
        page_size: 4096,
        ..Options::new("f")
    };
    let mut sim = Sim::new(1, Config::default());
    let (first, page) = process::run(&mut sim, |rt| {
        let pager = Pager::create(rt, &options).unwrap();
        pager.close();
        (pager.position(Lsn::from_raw(1)), pager.lives_page())
    });
    process::run(&mut sim, |rt| {
        Pager::open(rt, &options).unwrap().0.close();
    });
    let mut files = sim.files();
    files.get_mut("f").unwrap()[page.get() as usize * 4096 + 100] ^= 1;
    let mut sim = Sim::with_files(2, Config::default(), files);
    let mut lives = Vec::new();
    for open in 1..=3 {
        process::run(&mut sim, |rt| {
            let (pager, _) = Pager::open(rt, &options).unwrap();
            assert_eq!(None, pager.on_history(first), "open {open}");
            for &at in &lives {
                assert_eq!(Some(true), pager.on_history(at), "open {open}");
            }
            let damage = Damage::Checksum;
            let found = vec![Finding::Page { pid: page, damage }];
            assert_eq!(found, pager.verify().findings, "open {open}");
            let held = pager.held_unwalked(page);
            assert_eq!(Some(Holder::Lives), held, "open {open}");
            pager.close();
            lives.push(pager.position(pager.durable()));
        });
    }
}
