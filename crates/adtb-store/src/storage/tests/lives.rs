use std::collections::BTreeSet;

use adtb_sim::{Action, Config, Match, Plan, Sim};
use adtb_testkit::process;
use adtb_testkit::seeds::assert_reached;

use super::{Lived, PAGES};
use crate::runtime::{IoError, OpKind};
use crate::storage::{Damage, Finding, Holder, Life, Lsn, Options, Pager, Position};

fn life(n: u64) -> Life {
    Life::from_le_bytes(n.to_le_bytes())
}

/// Contract: a list out of room forgets the lives of its oldest page and takes no more pages, and
/// a life it forgot is told from one that is not the file's, wherever a crash ends the open that
/// drops them.
///
/// Space: a list filled up to its last entry, then four opens, with every fourth device event of the
/// second, which drops the oldest page, x one image a crash there may leave.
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
    let mut crashed = 0;
    for open in 1..=4 {
        if open == 2 {
            sim.record();
        }
        process::run(&mut sim, |rt| {
            let (pager, _) = Pager::open(rt, &options).unwrap();
            pages.insert(pager.lives().lock(pager.rt()).pages.len());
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
        if open != 2 {
            continue;
        }
        let recording = sim.recording();
        for at in (0..=recording.len()).step_by(4) {
            for image in recording.images(at, 1, at as u64) {
                let mut sim = Sim::with_files(3, Config::default(), image);
                process::run(&mut sim, |rt| {
                    let (pager, _) = Pager::open(rt, &options).unwrap();
                    let reach = |n: usize| {
                        pager.on_history(Position {
                            epoch: 0,
                            lsn: Lsn::from_raw(n as u64 * 10 + 5),
                            life: life(n as u64),
                        })
                    };
                    assert_ne!(Some(false), reach(1), "event {at}");
                    for n in (2 * room + 1..PAGES * room - 1).step_by(97) {
                        assert_eq!(Some(true), reach(n), "event {at}, life {n}");
                    }
                    assert_eq!(Some(true), pager.on_history(first), "event {at}");
                    let found = pager.verify().findings;
                    assert_eq!(Vec::<Finding>::new(), found, "event {at}");
                    crashed += usize::from(pager.lives().lock(pager.rt()).forgot);
                    pager.close();
                });
            }
        }
    }
    assert_eq!(BTreeSet::from([PAGES]), pages);
    assert_reached(
        "a crash of the open that drops the oldest lives",
        crashed,
        5,
    );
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

/// Contract: opens that go on past a page of the list the device refuses to read tell which page,
/// know the lives newer than it and forget the others, and write nothing over it: the open that reads
/// it again knows every life, and that no other is one of the file's.
///
/// Space: each page of a list of three, its newest with room for one entry more, refused by 1 to 3
/// opens running.
#[test]
fn a_list_goes_on_past_a_page_refused_and_is_whole_once_the_page_reads_again() {
    const PAGE: u64 = 4096;
    let options = |name| Options {
        page_size: 4096,
        ..Options::new(name)
    };
    let room = (4096 - 24 - 24) / 32;
    let lives = 3 * room as u64 - 3;
    let entry = |n: u64| Lived {
        life: life(n),
        epoch: 0,
        start: Lsn::from_raw(n * 10),
        end: Lsn::from_raw(n * 10 + 10),
    };
    let in_life = |n: u64| Position {
        epoch: 0,
        lsn: Lsn::from_raw(n * 10 + 5),
        life: life(n),
    };
    let mut sim = Sim::new(1, Config::default());
    let pages = process::run(&mut sim, |rt| {
        let pager = Pager::create(rt, &options("f")).unwrap();
        let source = Pager::create(pager.rt().clone(), &options("source")).unwrap();
        source.lives().lock(source.rt()).lived = (1..=lives).map(entry).collect();
        pager.continue_lives(&source).unwrap();
        source.close();
        let pages = pager.lives().lock(pager.rt()).pages.clone();
        pager.close();
        pages
    });
    assert_eq!(3, pages.len());
    let seeded = sim.files();
    for (nth, &page) in pages.iter().enumerate() {
        for refused in 1..=3 {
            let what = format!("page {nth} refused by {refused} opens");
            let mut sim = Sim::with_files(2, Config::default(), seeded.clone());
            let mut own = Vec::new();
            for open in 0..=refused {
                process::run(&mut sim, |rt| {
                    if open < refused {
                        let read = Match::kind(OpKind::Read).path("f");
                        let read = read.covers(page.get() * PAGE);
                        rt.plan(Plan::new().rule(read, Action::Fail(IoError::Failed)));
                    }
                    let (pager, _) = Pager::open(rt, &options("f")).unwrap();
                    let unread = pager.unread_lives().map(|(e, _)| (e.pid, e.damage));
                    let known = if open < refused {
                        assert_eq!(Some((page, Damage::Unreadable)), unread, "{what}");
                        assert_eq!(None, pager.on_history(in_life(1 << 40)), "{what}");
                        (nth + 1) * room
                    } else {
                        assert_eq!(None, unread, "{what}");
                        assert_eq!(Some(false), pager.on_history(in_life(1 << 40)), "{what}");
                        0
                    };
                    for n in 1..lives {
                        let on = (n as usize > known).then_some(true);
                        assert_eq!(on, pager.on_history(in_life(n)), "{what}: life {n}");
                    }
                    for &at in &own {
                        assert_eq!(Some(true), pager.on_history(at), "{what}: {at:?}");
                    }
                    pager.close();
                    own.push(pager.position(pager.durable()));
                });
            }
        }
    }
}
