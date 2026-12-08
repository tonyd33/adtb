//! Lost and misdirected writes, refused where they were meant and at the reopen.

use super::*;
use crate::storage::block::{Mode, batch_at, scan};
use crate::storage::driver::Driver;
use crate::storage::header::{self, FileHeader, REGION};
use crate::storage::log::{Segments, parse_segment};
use crate::storage::record::Record;

/// Returns the page the first misdirected write to the data file in `trace` landed on.
fn misdirected_to(trace: &str) -> Pid {
    let (_, _, at) = traced(trace, "fault misdirect")
        .find(|(path, ..)| path.ends_with(NAME))
        .expect("no write to the data file was misdirected");
    Pid(at / PAGE as u64)
}

#[test]
fn a_misdirected_page_write_is_refused_where_it_was_meant_and_where_it_landed() {
    let layout = Layout {
        log_block: PAGE as u32,
        ..PLAIN
    };
    let mut landed_on_a_read_page = false;
    for seed in 0..adtb_testkit::profile::deep(4) {
        let mut sim = Sim::new(
            seed,
            Config {
                faults: Faults::none(PAGE as u64),
                ..Config::default()
            },
        );
        let client = Client::new();
        setup(&mut sim, &client, layout);
        let pages = client.world.lock().unwrap().pages.clone();
        let mut seen = None;
        let outcome = sim.run(|rt| {
            let (p, _) = Pager::open(rt.clone(), &options(layout)).unwrap();
            let misdirect = Faults {
                misdirect_p: 1.0,
                ..Faults::none(PAGE as u64)
            };
            let (expected, found) = flush_first_under(&rt, &p, &pages, misdirect);
            let mut refused = BTreeMap::new();
            for _ in 0..3 {
                for &pid in &pages[1..] {
                    if let Err(e) = p.read(pid) {
                        refused.insert(pid, e.damage);
                    }
                }
            }
            let back = p.read(pages[0]).map(|_| ()).map_err(|e| e.damage);
            seen = Some((Damage::Stale { expected, found }, back, refused));
        });
        assert_eq!(Outcome::Finished, outcome, "seed {seed}");
        let (stale, back, refused) = seen.unwrap();
        assert_eq!(Err(stale), back, "seed {seed}");
        let landed = misdirected_to(&sim.trace());
        let hit: BTreeMap<Pid, Damage> = pages[1..]
            .contains(&landed)
            .then_some((landed, Damage::Checksum))
            .into_iter()
            .collect();
        landed_on_a_read_page |= !hit.is_empty();
        assert_eq!(hit, refused, "seed {seed}");
    }
    assert!(
        landed_on_a_read_page,
        "no misdirected write landed on a page read back"
    );
}

const OVER: &str = "over the log recovery reads";

/// Returns faults that inject nothing over 512-byte sectors, writing a page of `layout` whole
/// when its pages are written atomically.
fn quiet(layout: Layout) -> Faults {
    Faults {
        atomic_unit: if layout.atomic { PAGE as u64 } else { 512 },
        ..Faults::none(512)
    }
}

/// Returns a simulator configuration whose device injects [`quiet`] faults for `layout`.
fn quiet_config(layout: Layout) -> Config {
    Config {
        faults: quiet(layout),
        ..Config::default()
    }
}

/// A forced log batch the device lost, with a later batch logged, or wrote elsewhere in its
/// segment at any sector, past the end of the log, below the batch recovery reads from or over
/// the log it reads, refuses the reopen at a gap: at the batch's LSN, or at the batch holding the
/// first byte it overwrote.
#[test]
fn a_log_batch_lost_or_written_elsewhere_refuses_the_reopen_at_its_gap() {
    let mut reached: BTreeMap<(&str, bool), usize> = BTreeMap::new();
    let seeds = 0..adtb_testkit::profile::deep(32);
    let cases = [Plain, WideLog, Everything].into_iter().flat_map(|shape| {
        let layout = shape.layout();
        seeds
            .clone()
            .flat_map(move |s| [(layout, s, true), (layout, s, false)])
    });
    for (layout, seed, lost) in cases {
        let quiet = quiet(layout);
        let mut sim = Sim::new(seed, quiet_config(layout));
        let client = Client::new();
        setup(&mut sim, &client, layout);
        let pages = client.world.lock().unwrap().pages.clone();
        let (mut earlier, mut starts) = (Vec::new(), Vec::new());
        let mut after = Lsn(0);
        let outcome = sim.run(|rt| {
            let (p, _) = Pager::open(rt.clone(), &options(layout)).unwrap();
            let change = |pid| {
                p.update(&[pid], |v| v[0][HEADER_LEN] ^= 1).unwrap();
                p.flush_log();
            };
            for &pid in pages.iter().cycle().take(40) {
                earlier.push(Probe::of(&p).durable());
                change(pid);
            }
            p.flush_pages(usize::MAX);
            starts.push(Probe::of(&p).durable());
            p.checkpoint();
            for &pid in &pages[..6] {
                starts.push(Probe::of(&p).durable());
                change(pid);
            }
            p.flush_pages(usize::MAX);
            starts.push(Probe::of(&p).durable());
            rt.set_faults(Faults {
                lost_write_p: f64::from(u8::from(lost)),
                misdirect_p: f64::from(u8::from(!lost)),
                ..quiet
            });
            change(pages[0]);
            after = Probe::of(&p).durable();
            rt.set_faults(quiet);
            if lost {
                change(pages[1]);
            }
        });
        assert_eq!(Outcome::Finished, outcome, "seed {seed}");
        let cut = starts.pop().unwrap();
        let from = starts[0];
        let landed = traced(&sim.trace(), "fault misdirect")
            .find_map(|(path, _, to)| log_range(path, to, after.0 - cut.0, layout));
        let batches: Vec<Lsn> = earlier.iter().chain(&starts).copied().collect();
        let over = landed
            .clone()
            .filter(|l| l.start < cut && l.end > from)
            .map(|l| {
                *batches
                    .iter()
                    .rev()
                    .find(|&&s| s <= l.start)
                    .expect("a batch holds it")
            });
        if let Some(l) = &landed {
            let class = match over {
                Some(_) => OVER,
                None if l.start >= cut => "past the log's end",
                None => "below the batch recovery reads from",
            };
            let aligned = l.start.0.is_multiple_of(u64::from(layout.log_block));
            *reached.entry((class, aligned)).or_default() += 1;
        }
        let refused = LogFinding {
            lsn: over.unwrap_or(cut),
            problem: LogProblem::Gap,
        };
        let outcome = sim.run(|rt| {
            assert_eq!(
                Some(OpenError::Log(refused)),
                Pager::open(rt, &options(layout)).err(),
                "{layout:?} seed {seed}: lost {lost}, landed at {landed:?}, batches {starts:?}"
            );
        });
        assert_eq!(Outcome::Finished, outcome, "seed {seed}");
    }
    for class in ["past the log's end", "below the batch recovery reads from"] {
        for aligned in [true, false] {
            let n = reached.get(&(class, aligned)).copied().unwrap_or(0);
            assert_reached(&format!("batches landed {class}, aligned {aligned}"), n, 2);
        }
    }
    let over = [true, false].map(|a| reached.get(&(OVER, a)).copied().unwrap_or(0));
    assert_reached(
        "batches landed over the log recovery reads",
        over[0] + over[1],
        2,
    );
}

/// Returns the path and the two numbers after it of each line of `trace` the fault `fault` wrote.
pub(super) fn traced<'a>(
    trace: &'a str,
    fault: &'a str,
) -> impl Iterator<Item = (&'a str, u64, u64)> {
    trace.lines().filter_map(move |l| {
        let (path, rest) = l.strip_prefix(fault)?.split_once('"')?.1.split_once('"')?;
        let mut n = rest
            .split(|c: char| !c.is_ascii_digit())
            .filter_map(|n| n.parse().ok());
        Some((path, n.next()?, n.next()?))
    })
}

/// Returns the LSNs `len` bytes at `offset` of the file at `path` hold, `None` when it is no
/// segment of the log of `layout`.
pub(super) fn log_range(path: &str, offset: u64, len: u64, layout: Layout) -> Option<Range<Lsn>> {
    let log = format!("{}/", options(layout).log_dir());
    let start = parse_segment(path.strip_prefix(&log)?)? + offset;
    Some(Lsn(start)..Lsn(start + len))
}

/// Returns the commits whose records the log of `layout` holds below `below`, read without an
/// open from the batch holding the redo LSN of the checkpoint the file header names, or from the
/// oldest batch when that checkpoint cannot be read, and that redo LSN or else the oldest batch:
/// the data file holds the commits below it.
pub(super) fn logged_below<R: Runtime>(
    rt: R,
    layout: Layout,
    below: Lsn,
) -> (BTreeSet<u64>, Option<Lsn>) {
    let o = options(layout);
    let block = layout.log_block as usize;
    let mut drv = Driver::alone(rt);
    let Ok((data, _)) = drv.open(&o.name, false) else {
        panic!("the data file is gone");
    };
    let copy = |drv: &mut Driver<R>, copy: u64| {
        let bytes = drv.read(data, copy * PAGE as u64, REGION).ok()?;
        FileHeader::decode(copy, &bytes)
    };
    let (first, second) = (copy(&mut drv, 0), copy(&mut drv, 1));
    let Some((_, header)) = header::choose(first, second) else {
        return (BTreeSet::new(), None);
    };
    let mut segments = Segments::new(o.log_dir(), (block, o.segment_size), header.file_id, PAGE);
    let mut img = segments.load(&mut drv);
    let redo = img.batch_start(header.checkpoint).and_then(|at| {
        let records = batch_at(&mut img, at)?.records(block).ok()?;
        records.into_iter().find_map(|(lsn, r)| match r {
            Record::Checkpoint { redo, .. } if lsn == header.checkpoint => Some(redo),
            _ => None,
        })
    });
    let from = match redo {
        Some(redo) => img.batch_start(redo),
        None => img.first_batch(),
    };
    let mut commits = BTreeSet::new();
    if let Some(from) = from {
        scan(&mut img, from, Mode::Verify, |batch, _| {
            for (lsn, record) in batch.records(block).unwrap_or_default() {
                if let Record::Commit { xid, .. } = record
                    && lsn < below
                {
                    commits.insert(xid);
                }
            }
        });
    }
    (commits, redo.or(from))
}

/// A log batch the device wrote elsewhere in its segment before a crash stopped its force
/// refuses the reopen at a gap, as a forced one does: at its LSN, or at the batch holding the
/// first byte it overwrote.
#[test]
fn an_unforced_log_batch_written_elsewhere_refuses_the_reopen_at_its_gap() {
    let mut reopened = 0;
    for seed in 0..adtb_testkit::profile::deep(8) {
        let mut sim = Sim::new(seed, Config::default());
        let client = Client::new();
        setup(&mut sim, &client, PLAIN);
        let pages = client.world.lock().unwrap().pages.clone();
        let (mut starts, mut cut) = (Vec::new(), Lsn(0));
        let log = format!("{}/", options(PLAIN).log_dir());
        let outcome = sim.run(|rt| {
            let (p, _) = Pager::open(rt.clone(), &options(PLAIN)).unwrap();
            for &pid in &pages[..6] {
                starts.push(Probe::of(&p).durable());
                p.update(&[pid], |v| v[0][HEADER_LEN] ^= 1).unwrap();
                p.flush_log();
            }
            p.flush_pages(usize::MAX);
            starts.push(Probe::of(&p).durable());
            p.checkpoint();
            cut = Probe::of(&p).durable();
            rt.set_faults(Faults {
                misdirect_p: 1.0,
                lose_unsynced: false,
                ..Faults::none(512)
            });
            let forces = Match::kind(OpKind::Sync).prefixed(&log);
            rt.plan(Plan::new().rule(forces, Action::Hold));
            rt.crash_after(Duration::from_millis(10));
            p.update(&[pages[0]], |v| v[0][HEADER_LEN] ^= 1).unwrap();
            p.flush_log();
        });
        assert_eq!(Outcome::Crashed, outcome, "seed {seed}");
        let landed = traced(&sim.trace(), "fault misdirect")
            .find_map(|(path, _, to)| log_range(path, to, 512, PLAIN))
            .expect("the batch's write was misdirected");
        reopened += 1;
        let over = (landed.start < cut && landed.end > starts[6])
            .then(|| starts.iter().rev().find(|&&s| s <= landed.start).copied())
            .flatten();
        let gap = LogFinding {
            lsn: over.unwrap_or(cut),
            problem: LogProblem::Gap,
        };
        let outcome = sim.run(|rt| {
            assert_eq!(
                Some(OpenError::Log(gap)),
                Pager::open(rt, &options(PLAIN)).err(),
                "seed {seed}: landed at {landed:?}"
            );
        });
        assert_eq!(Outcome::Finished, outcome, "seed {seed}");
    }
    assert_reached("reopens after an unforced misdirected batch", reopened, 4);
}
