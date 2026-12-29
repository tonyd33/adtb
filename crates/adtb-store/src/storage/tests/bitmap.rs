//! A lost bitmap group: an open stores the group count, so a lost group's bitmap page is damage
//! and never free space, and no crash while a file crosses into a second group refuses it.

use std::collections::{BTreeMap, BTreeSet};

use adtb_sim::{Config, Sim, SimRuntime};
use adtb_testkit::damage::{DataFile, Files};
use adtb_testkit::process::finished;
use adtb_testkit::profile::{assert_reached, sweep};

use crate::storage::{
    self, Crc32c, Damage, HEADER_LEN, Lsn, Options, PageError, PageKind, Pager, Pid, Shape,
};
use crate::storage::{Bitmapped, Holder, Phase};

const FILE: &str = "lost_bitmap.adt";
const SMALL_PAGE: usize = 4096;
const SMALL_SPAN: u64 = ((SMALL_PAGE - HEADER_LEN) * 8) as u64;
const HEADER_REGION: usize = 4096;
const SMALL: DataFile = DataFile::new(FILE, SMALL_PAGE);

fn stored_groups(files: &Files, data: DataFile) -> [u64; 2] {
    [0, 1].map(|copy| {
        let at = HEADER_REGION - 8;
        u64::from_le_bytes(
            data.page(files, Pid::from_raw(copy))[at..at + 8]
                .try_into()
                .unwrap(),
        )
    })
}

/// Returns `files` as an engine that never stored the group count would have left them.
fn before_the_group_count(files: &Files, data: DataFile) -> Files {
    let mut files = files.clone();
    for copy in 0..2 {
        let region = &mut data.page_mut(&mut files, Pid::from_raw(copy))[..HEADER_REGION];
        region[HEADER_REGION - 8..].fill(0);
        region[8..12].fill(0);
        let sum = Crc32c::new()
            .update(&copy.to_le_bytes())
            .update(region)
            .finish();
        region[8..12].copy_from_slice(&sum.to_le_bytes());
    }
    files
}

fn small_options() -> Options {
    Options {
        page_size: SMALL_PAGE as u32,
        log_block: 512,
        segment_size: 1 << 20,
        pool_frames: 16,
        max_pages: 2 * SMALL_SPAN + 64,
        ..Options::new(FILE)
    }
}

fn pager_of(rt: SimRuntime) -> Pager<SimRuntime> {
    Pager::open(rt, &small_options()).unwrap().0
}

fn take(pager: &Pager<SimRuntime>) -> Pid {
    pager.allocate(1, PageKind::Catalog, 1).unwrap()
}

/// Returns the files of a closed pager whose first group is full, every bit naming a page inside
/// the file.
fn full_group() -> Files {
    let mut sim = Sim::new(1, Config::default());
    finished(&mut sim, |rt| {
        let pager = Pager::create(rt, &small_options()).unwrap();
        pager
            .update(&[Pid::FIRST_DATA], |v| {
                v[0][HEADER_LEN..SMALL_PAGE - 1].fill(0xff);
                v[0][SMALL_PAGE - 1] = 0x7f;
            })
            .unwrap();
        assert_eq!(Pid::from_raw(SMALL_SPAN - 1), take(&pager));
        pager.close();
    });
    sim.files()
}

/// Returns the files of a closed pager with a page in the second group, and that page.
fn grown() -> (Files, Pid) {
    let mut sim = Sim::with_files(1, Config::default(), full_group());
    let mut named = None;
    finished(&mut sim, |rt| {
        let pager = pager_of(rt);
        named = Some(take(&pager));
        pager.close();
    });
    let named = named.unwrap();
    assert_eq!(Pid::from_raw(SMALL_SPAN + 1), named);
    (sim.files(), named)
}

fn small_cut(files: &Files, pages: u64) -> Files {
    let mut files = files.clone();
    SMALL.truncate(&mut files, pages as usize);
    files
}

/// Returns the damage a cut or zeroing of the second group's bitmap page in `files` gives it:
/// stale, at the LSN that page has in `files`.
fn lost_damage(files: &Files) -> Damage {
    Damage::Stale {
        expected: storage::lsn(SMALL.page(files, Pid::from_raw(SMALL_SPAN))),
        found: Lsn::from_raw(0),
    }
}

/// Assert an allocation and a free refuse the lost second group with `damage` and the file keeps
/// its pages but the damage list and the list of lives.
fn assert_second_group_refused(files: Files, named: Pid, damage: Damage, what: &str) {
    let before = files[FILE].clone();
    let mut sim = Sim::with_files(1, Config::default(), files);
    let mut own = [Pid::from_raw(0); 2];
    finished(&mut sim, |rt| {
        let pager = pager_of(rt);
        own = [pager.damage_list_page(), pager.lives_page()];
        let lost = PageError {
            pid: Pid::from_raw(SMALL_SPAN),
            damage,
        };
        assert_eq!(
            lost,
            pager.allocate(1, PageKind::Catalog, 1).unwrap_err(),
            "{what}: allocate"
        );
        assert_eq!(lost, pager.free(named).unwrap_err(), "{what}: free");
        assert_eq!(
            Some(BTreeSet::from([Holder::Bitmap])),
            pager
                .holders_meeting(
                    &BTreeSet::from([Pid::from_raw(SMALL_SPAN)]),
                    Phase::Opening,
                    |_| {}
                )
                .remove(&Pid::from_raw(SMALL_SPAN))
                .flatten(),
            "{what}"
        );
        pager.close();
    });
    let after = &sim.files()[FILE];
    assert_eq!(before.len(), after.len(), "{what}: length");
    for (i, (x, y)) in before
        .chunks(SMALL_PAGE)
        .zip(after.chunks(SMALL_PAGE))
        .enumerate()
    {
        let page = Pid::from_raw(i as u64);
        assert!(
            page < Pid::FIRST_DATA || own.contains(&page) || x == y,
            "{what}: page {i} changed"
        );
    }
}

type Call = fn(&Pager<SimRuntime>, Pid) -> Result<(), PageError>;

#[test]
fn the_bitmap_gate_refuses_a_bitmap_page_of_another_kind_under_either_latch() {
    let (files, named) = grown();
    let map = Pid::from_raw(SMALL_SPAN);
    let calls: [(&str, Call); 2] = [
        ("allocate", |p, _| {
            p.allocate(1, PageKind::Catalog, 1).map(drop)
        }),
        ("free", |p, named| p.free(named).map(drop)),
    ];
    for (what, call) in calls {
        let mut sim = Sim::with_files(1, Config::default(), files.clone());
        finished(&mut sim, |rt| {
            let pager = pager_of(rt);
            pager
                .update(&[map], |v| {
                    v[0][storage::FIRST_EDITABLE..HEADER_LEN]
                        .copy_from_slice(&storage::header_edit(1, PageKind::Catalog, 1, 0));
                })
                .unwrap();
            let refused = PageError {
                pid: map,
                damage: Damage::Shape(Shape::Kind),
            };
            assert_eq!(Err(refused), call(&pager, named), "{what}");
        });
    }
}

/// How the second group's bitmap page is lost.
#[derive(Clone, Copy, Debug)]
enum Lost {
    /// Cut away after an open.
    Cut,
    /// Zeroed with no open between.
    ZeroedUnopened,
}

/// Space: a page granted in the second group by a closed session, or only in the log and recovered,
/// with the header's group count erased as an engine before the count left it; an open of each,
/// then the second group's bitmap page cut away, and for the closed session zeroed with no open
/// between.
#[test]
fn an_open_stores_the_group_count_so_a_lost_group_is_refused_and_never_reused() {
    let mut cells = Vec::new();
    for (source, made) in [
        ("grown", grown as fn() -> _),
        ("recovered", crashed_after_growing),
    ] {
        let (base, named) = made();
        let files = before_the_group_count(&base, SMALL);
        assert_eq!([0, 0], stored_groups(&files, SMALL), "{source}");
        let mut sim = Sim::with_files(1, Config::default(), files.clone());
        finished(&mut sim, |rt| {
            let pager = pager_of(rt);
            assert_eq!(BTreeMap::new(), pager.damaged());
            assert_eq!(Bitmapped::Allocated, pager.bitmapped(named));
            pager.close();
        });
        let opened = sim.files();
        assert!(stored_groups(&opened, SMALL).contains(&2), "{source}");
        for damage in [Lost::Cut, Lost::ZeroedUnopened] {
            let from = match damage {
                Lost::ZeroedUnopened if source == "grown" => &files,
                Lost::ZeroedUnopened => continue,
                Lost::Cut => &opened,
            };
            let mut damaged = from.clone();
            match damage {
                Lost::Cut => SMALL.truncate(&mut damaged, SMALL_SPAN as usize),
                Lost::ZeroedUnopened => SMALL.zero(&mut damaged, Pid::from_raw(SMALL_SPAN)),
            }
            let what = format!("{source}, {damage:?}");
            assert_second_group_refused(damaged, named, lost_damage(from), &what);
            cells.push(what);
        }
    }
    assert_eq!(3, cells.len(), "{cells:?}");
}

/// Returns the files of a pager whose grant of a page in the second group is only in the log.
fn crashed_after_growing() -> (Files, Pid) {
    let mut sim = Sim::with_files(1, Config::default(), full_group());
    let mut named = None;
    finished(&mut sim, |rt| {
        let pager = pager_of(rt);
        named = Some(take(&pager));
        pager.flush_log();
    });
    (sim.files(), named.unwrap())
}

#[test]
fn a_crash_in_recovery_then_a_cut_never_reuses_a_named_page() {
    adtb_heap_cap::raise_cap(2 << 30);
    let (files, named) = crashed_after_growing();
    let mut sim = Sim::with_files(1, Config::default(), files);
    sim.record();
    finished(&mut sim, |rt| drop(pager_of(rt)));
    let recording = sim.recording();
    for at in 0..=recording.len() {
        for image in recording.images(at, 2, at as u64) {
            let what = format!("crash at {at}");
            let mut sim = Sim::with_files(1, Config::default(), small_cut(&image, SMALL_SPAN));
            finished(&mut sim, |rt| {
                let pager = pager_of(rt);
                assert_ne!(Bitmapped::Free, pager.bitmapped(named), "{what}");
                if let Ok(pid) = pager.allocate(1, PageKind::Catalog, 1) {
                    assert_ne!(named, pid, "{what}");
                }
            });
        }
    }
}

/// Allocate into the second group, free, flush and checkpoint in the orders a crash can split, the
/// second group's pages written before the checkpoint that stores its count.
fn cross_a_group(pager: &Pager<SimRuntime>) {
    let first = take(pager);
    pager.flush_log();
    let second = take(pager);
    pager.flush_pages(usize::MAX);
    pager.checkpoint();
    pager.flush_pages(usize::MAX);
    pager.free(first).unwrap();
    pager.checkpoint();
    pager.free(second).unwrap();
    take(pager);
    pager.flush_log();
    pager.flush_pages(1);
    pager.close();
}

#[test]
fn no_crash_while_crossing_a_group_refuses_a_healthy_file() {
    adtb_heap_cap::raise_cap(2 << 30);
    let mut shapes: BTreeMap<(bool, [u64; 2]), usize> = BTreeMap::new();
    for seed in sweep(0..1) {
        let mut sim = Sim::with_files(seed, Config::default(), full_group());
        sim.record();
        finished(&mut sim, |rt| cross_a_group(&pager_of(rt)));
        let recording = sim.recording();
        for at in 0..=recording.len() {
            for image in recording.images(at, 4, seed + at as u64) {
                let what = format!("seed {seed} crash at {at}");
                let past = (SMALL.bytes(&image).len() / SMALL_PAGE) as u64 > SMALL_SPAN;
                *shapes
                    .entry((past, stored_groups(&image, SMALL)))
                    .or_insert(0) += 1;
                let mut sim = Sim::with_files(seed, Config::default(), image);
                finished(&mut sim, |rt| {
                    let pager = pager_of(rt);
                    assert_eq!(BTreeMap::new(), pager.damaged(), "{what}");
                    let before = pager
                        .allocated()
                        .unwrap_or_else(|e| panic!("{what}: {e:?}"));
                    let pid = pager
                        .allocate(1, PageKind::Catalog, 1)
                        .unwrap_or_else(|e| panic!("{what}: {e:?}"));
                    assert!(!before.contains(&pid), "{what}: {pid:?} was allocated");
                    let mut after = before;
                    after.push(pid);
                    after.sort_unstable();
                    assert_eq!(Ok(after), pager.allocated(), "{what}");
                    assert_eq!(BTreeSet::new(), pager.quarantined(), "{what}");
                    pager.close();
                });
            }
        }
    }
    let past_one = shapes.get(&(true, [1, 1])).copied().unwrap_or(0);
    assert_reached(
        &format!("a file past the first group under a count of one group; shapes {shapes:?}"),
        past_one,
        1,
    );
}
