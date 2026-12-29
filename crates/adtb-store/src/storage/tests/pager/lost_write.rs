//! Lost and misdirected writes, refused where they were meant and at the reopen.

use super::*;
use crate::storage::block::{BlockState, LogImage, Mode, Slot, batch_at, read_block, scan};
use crate::storage::driver::Driver;
use crate::storage::header::{self, FileHeader, REGION};
use crate::storage::log::{FileSource, Segments, parse_segment};
use crate::storage::record::Record;

/// Returns the page the first misdirected write to the data file in `trace` landed on.
fn misdirected_to(trace: &str) -> Pid {
    let (_, _, at) = traced(trace, "fault misdirect")
        .find(|(path, ..)| path.ends_with(NAME))
        .expect("no write to the data file was misdirected");
    Pid::from_raw(at / PAGE as u64)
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
        )
        .with_trace();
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
pub(super) fn quiet(layout: Layout) -> Faults {
    let unit = if layout.atomic { PAGE as u64 } else { 512 };
    Faults {
        geometry: Geometry::new(512, unit).expect("a page is whole sectors"),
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
        let mut sim = Sim::new(seed, quiet_config(layout)).with_trace();
        let client = Client::new();
        setup(&mut sim, &client, layout);
        let pages = client.world.lock().unwrap().pages.clone();
        let (mut earlier, mut starts) = (Vec::new(), Vec::new());
        let mut after = Lsn::from_raw(0);
        let outcome = sim.run(|rt| {
            let (p, _) = Pager::open(rt.clone(), &options(layout)).unwrap();
            let change = |pid| {
                p.update(&[pid], |v| v[0][HEADER_LEN] ^= 1).unwrap();
                p.flush_log();
            };
            for &pid in pages.iter().cycle().take(40) {
                earlier.push(p.durable());
                change(pid);
            }
            p.flush_pages(usize::MAX);
            starts.push(p.durable());
            p.checkpoint();
            for &pid in &pages[..6] {
                starts.push(p.durable());
                change(pid);
            }
            p.flush_pages(usize::MAX);
            starts.push(p.durable());
            rt.set_faults(Faults {
                lost_write_p: f64::from(u8::from(lost)),
                misdirect_p: f64::from(u8::from(!lost)),
                ..quiet
            });
            change(pages[0]);
            after = p.durable();
            rt.set_faults(quiet);
            if lost {
                change(pages[1]);
            }
        });
        assert_eq!(Outcome::Finished, outcome, "seed {seed}");
        let cut = starts.pop().unwrap();
        let from = starts[0];
        let landed = traced(&sim.trace(), "fault misdirect")
            .find_map(|(path, _, to)| log_range(path, to, after.get() - cut.get(), layout));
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
            let aligned = l.start.get().is_multiple_of(u64::from(layout.log_block));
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
    Some(Lsn::from_raw(start)..Lsn::from_raw(start + len))
}

/// Returns the file header of the database of `layout` and its log as the files hold it, read
/// without an open, `None` when neither copy of the header decodes.
///
/// Panics:
/// - The data file is gone.
fn log_image<R: Runtime>(rt: R, layout: Layout) -> Option<(FileHeader, LogImage<FileSource<R>>)> {
    let o = options(layout);
    let mut drv = Driver::alone(rt);
    let Ok((data, _)) = drv.open(&o.name, false) else {
        panic!("the data file is gone");
    };
    let copy = |drv: &mut Driver<R>, copy: u64| {
        let (bytes, _) = drv.read(data, copy * PAGE as u64, REGION).ok()?;
        FileHeader::decode(copy, &bytes)
    };
    let (first, second) = (copy(&mut drv, 0), copy(&mut drv, 1));
    let (_, header) = header::choose(first, second)?;
    let block = layout.log_block as usize;
    let (dir, size) = (o.log_dir(), o.segment_size);
    let mut segments = Segments::new(dir, block, size, header.file_id, PAGE);
    let img = segments.load(&mut drv);
    Some((header, img))
}

/// Returns each of `lost`, the LSNs of a write to the log the device lost, widened to every batch
/// the log of `layout` holds a block of that the write held part of, read without an open.
pub(super) fn lost_batches<R: Runtime>(
    rt: R,
    layout: Layout,
    lost: &[Range<Lsn>],
) -> Vec<Range<Lsn>> {
    if lost.is_empty() {
        return Vec::new();
    }
    let Some((header, mut img)) = log_image(rt, layout) else {
        return lost.to_vec();
    };
    let block = img.block() as u64;
    let mut spans = Vec::new();
    let mut next = img.block_from(Lsn::from_raw(0));
    while let Some(at) = next {
        next = img.block_from(at.plus(block));
        if let Slot::Bytes(b) = img.slot(at)
            && let BlockState::Valid(h, _) = read_block(at, &b)
            && h.file_id == header.file_id
        {
            let start = at.get() - u64::from(h.index) * block;
            spans.push(Lsn::from_raw(start)..Lsn::from_raw(start + u64::from(h.count) * block));
        }
    }
    lost.iter()
        .map(|w| {
            let held = spans.iter().filter(|s| s.start < w.end && w.start < s.end);
            let start = held.clone().map(|s| s.start).fold(w.start, Lsn::min);
            let end = held.map(|s| s.end).fold(w.end, Lsn::max);
            start..end
        })
        .collect()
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
    let block = layout.log_block as usize;
    let Some((header, mut img)) = log_image(rt, layout) else {
        return (BTreeSet::new(), None);
    };
    let redo = img.batch_start(header.checkpoint).and_then(|at| {
        let batch = batch_at(&mut img, at)?;
        batch.records(block).find_map(|r| match r {
            Ok((lsn, Record::Checkpoint { redo, .. })) if lsn == header.checkpoint => Some(redo),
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
            for (lsn, record) in batch.records(block).map_while(Result::ok) {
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
        let mut sim = Sim::new(seed, Config::default()).with_trace();
        let client = Client::new();
        setup(&mut sim, &client, PLAIN);
        let pages = client.world.lock().unwrap().pages.clone();
        let (mut starts, mut cut) = (Vec::new(), Lsn::from_raw(0));
        let log = format!("{}/", options(PLAIN).log_dir());
        let outcome = sim.run(|rt| {
            let (p, _) = Pager::open(rt.clone(), &options(PLAIN)).unwrap();
            for &pid in &pages[..6] {
                starts.push(p.durable());
                p.update(&[pid], |v| v[0][HEADER_LEN] ^= 1).unwrap();
                p.flush_log();
            }
            p.flush_pages(usize::MAX);
            starts.push(p.durable());
            p.checkpoint();
            cut = p.durable();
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
        let at = format!("seed {seed}: landed at {landed:?}");
        let outcome = sim.run(|rt| match Pager::open(rt, &options(PLAIN)).err() {
            Some(OpenError::Log(LogFinding { lsn, problem })) => {
                assert_eq!(over.unwrap_or(cut), lsn, "{at}");
                // Over the last batch forced, nothing follows the gap.
                let last = over.is_some() && matches!(problem, LogProblem::Lost { .. });
                assert!(last || problem == LogProblem::Gap, "{at}: {problem:?}");
            }
            other => panic!("{at}: {other:?}"),
        });
        assert_eq!(Outcome::Finished, outcome, "seed {seed}");
    }
    assert_reached("reopens after an unforced misdirected batch", reopened, 4);
}

/// Threads over log segments of 32 blocks, crashed by a failed write of the batch after one whose
/// write to one side of a segment boundary the device lost: each seed draws the boundary and
/// loses each side in turn, and seeds are drawn until the open refuses three cases. Each case is
/// checked as a crash round is, and one that opens has lost no acknowledged commit.
#[test]
fn a_batch_lost_on_one_side_of_a_segment_boundary_is_refused_or_loses_nothing() {
    silence_fatal_panics();
    let layout = Layout {
        segment: 32 * 512,
        ..THREADED
    };
    let segment = |base: u64| format!("{}/{base:016x}", options(layout).log_dir());
    let writes = Match::kind(OpKind::Write);
    let mut reached = 0;
    let mut run = |seed: u64| {
        for lose_first in [true, false] {
            let boundary = layout.segment * (1 + seed % 3);
            let (lost_in, lost_at) = if lose_first {
                (boundary - layout.segment, layout.segment - 512)
            } else {
                (boundary, 0)
            };
            let plan = Plan::new()
                .first(
                    writes.clone().path(&segment(lost_in)).covers(lost_at),
                    Action::Lose,
                )
                .rule(
                    writes
                        .clone()
                        .path(&segment(boundary))
                        .except(writes.clone().offset(0)),
                    Action::Fail(IoError::Failed),
                );
            let case = format!("seed {seed} lose_first {lose_first}");
            let mut sim = Sim::new(seed, Config::default()).with_trace();
            let client = Client::new();
            setup(&mut sim, &client, layout);
            let c = client.clone();
            let outcome = run_process(
                &mut sim,
                Box::new(|rt| {
                    rt.plan(plan);
                    drive(rt.clone(), &Host::sim(&rt), &c, layout, 400);
                }),
            );
            assert_eq!(Outcome::Crashed, outcome, "{case}");
            let pages = client.world.lock().unwrap().pages.clone();
            let mut report = Report::default();
            let trace = sim.trace();
            let lines: Vec<&str> = trace.lines().collect();
            let at = lines
                .iter()
                .position(|l| l.trim() == "planned Lose")
                .unwrap();
            let id = lines[at - 1].split_once("complete ").unwrap().1;
            let write = lines[..at]
                .iter()
                .rfind(|l| l.contains(&format!("submit {id} ")))
                .unwrap();
            let number = |name| write.split_once(name).unwrap().1.split([',', ' ']).next();
            let offset: u64 = number("offset: ").unwrap().parse().unwrap();
            let len: u64 = number("len: ").unwrap().parse().unwrap();
            let lost = [Lsn::from_raw(lost_in + offset)..Lsn::from_raw(lost_in + offset + len)];
            assert_eq!(
                Outcome::Finished,
                sim.run(|rt| report = inspect(rt, &pages, layout, &lost)),
                "{case}"
            );
            report.damage_allowed = true;
            let world = client.world.lock().unwrap();
            judge(&mut report, &client.ledger, &world);
            let violations: Vec<Violation> = check(&client.ledger, &report)
                .into_iter()
                .filter(|v| !report.allows(v))
                .collect();
            assert_eq!(Vec::<Violation>::new(), violations, "{case}: {report:?}");
            if report.end.is_none() {
                reached += 1;
            } else {
                assert!(report.lost.is_empty(), "{case}: {report:?}");
            }
        }
        reached < 3
    };
    adtb_testkit::profile::draw_until(sweep(1200..1204), 1204..1300, &mut run);
    assert_reached(
        "opens refused for a batch lost on one side of a boundary",
        reached,
        3,
    );
}

/// The log's tail is lost with the header copy that says it was forced, so the open takes the log
/// that is left.
#[test]
fn a_page_whose_only_records_are_in_the_lost_log_tail_is_an_unlogged_write() {
    let mut sim = Sim::new(4, Config::default());
    setup(&mut sim, &Client::new(), PLAIN);
    let (cut, pid) = with_pager(&mut sim, |p| {
        p.flush_log();
        let cut = p.durable();
        while p.appended().get() < cut.get() + 16 * PAGE as u64 {
            p.reserve_xids(1);
        }
        let pid = p.allocate(1, PageKind::HeapSlotted, 7).unwrap();
        p.update(&[pid], |v| v[0][HEADER_LEN] ^= 1).unwrap();
        p.flush_log();
        p.flush_pages(usize::MAX);
        (cut, pid)
    });
    let mut files = sim.files();
    let dir = format!("{}/", options(PLAIN).log_dir());
    let segment = options(PLAIN).segment_size;
    for (path, bytes) in files.iter_mut().filter(|(path, _)| path.starts_with(&dir)) {
        let base = u64::from_str_radix(&path[dir.len()..], 16).unwrap();
        let from = cut.get().saturating_sub(base).min(segment) as usize;
        bytes[from..].fill(0);
    }
    let seq = |n| {
        let page = DATA.page(&files, Pid::from_raw(n));
        u64::from_le_bytes(page[16..24].try_into().unwrap())
    };
    let newest = Pid::from_raw(u64::from(seq(1) > seq(0)));
    DATA.page_mut(&mut files, newest)[70] ^= 0x10;
    let pages = (DATA.bytes(&files).len() / PAGE) as u64;
    let past: Vec<(Pid, Lsn)> = (Pid::FIRST_DATA.get()..pages)
        .map(|n| {
            (
                Pid::from_raw(n),
                crate::storage::lsn(DATA.page(&files, Pid::from_raw(n))),
            )
        })
        .filter(|&(_, lsn)| lsn >= cut)
        .collect();
    assert!(past.iter().any(|&(p, _)| p == pid), "{past:?}");
    let mut sim = Sim::with_files(1, Config::default(), files.clone());
    let (end, findings) = recovered_with(&mut sim, |p| p.verify().findings);
    assert_eq!(cut, end);
    let mut expected: Vec<Finding> = past
        .iter()
        .flat_map(|&(p, l)| past_end(p, cut, l))
        .collect();
    expected.sort();
    assert_eq!(expected, findings);
    let stale = |&(pid, found): &(Pid, Lsn)| {
        let damage = Damage::Stale {
            expected: cut,
            found,
        };
        (pid, found, Err(PageError { pid, damage }))
    };
    let refused: Vec<_> = past.iter().map(stale).collect();
    let highest = past.iter().map(|&(_, l)| l).max().unwrap();
    for append_past in [false, true] {
        let mut sim = Sim::with_files(1, Config::default(), files.clone());
        let (_, read) = recovered_with(&mut sim, |p| {
            let mut appends = 0;
            while append_past && p.appended() <= highest {
                p.reserve_xids(1);
                appends += 1;
                assert!(appends < 100_000, "the log passes LSN {highest:?}");
            }
            let next = p.appended();
            let read = |&(pid, found): &(Pid, Lsn)| (pid, found, p.read(pid).map(|_| ()));
            let read: Vec<_> = past.iter().map(read).collect();
            assert!(
                past.iter().all(|&(_, l)| (l < next) == append_past),
                "{next:?}"
            );
            read
        });
        assert_eq!(refused, read, "appended past every page: {append_past}");
    }
}
