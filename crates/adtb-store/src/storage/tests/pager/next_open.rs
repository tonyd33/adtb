//! The open after an unarmed one.

use super::*;

type Files = BTreeMap<String, Vec<u8>>;

/// Returns what an open of `files` shows of `pages` on a device that reads every sector, given
/// `lost`, the LSNs of each write to the log the device lost.
pub(super) fn inspect_next(
    files: Files,
    pages: &[Pid],
    layout: Layout,
    lost: &[Range<Lsn>],
) -> Report {
    let faults = lost_write::quiet(layout);
    let config = Config {
        faults,
        ..Config::default()
    };
    let mut report = None;
    // The calling thread may already run a simulation.
    std::thread::scope(|s| {
        s.spawn(|| {
            let mut sim = Sim::with_files(1, config, files);
            let outcome = sim.run(|rt| report = Some(inspect(rt, pages, layout, lost)));
            assert_eq!(Outcome::Finished, outcome, "the open after an unarmed one");
        });
    });
    report.expect("a finished run returns")
}

/// Judge `report`, or, when its open is unarmed, what `next` returns of the next open. Every call
/// but `verify` and `dump` fails on an unarmed open, so there a page missing an acknowledged write
/// is counted, and the next open must refuse it or hold the write.
///
/// Postconditions:
/// - The report returned holds each problem of both opens and each failed read of both.
/// - An unarmed open whose `verify` names no failed read is a problem.
pub(super) fn judge_served(
    mut report: Report,
    next: impl FnOnce() -> Report,
    ledger: &Ledger,
    world: &World,
) -> Report {
    if !report.unarmed {
        judge(&mut report, ledger, world);
        return report;
    }
    report.withheld = Some(0);
    judge(&mut report, ledger, world);
    let mut served = next();
    served.damage_allowed = report.damage_allowed;
    served.earlier = report.earlier;
    judge(&mut served, ledger, world);
    if report.unread.is_empty() {
        served
            .problems
            .push("an unarmed open names no failed read".to_owned());
    }
    served.problems.extend(report.problems);
    served.unread.extend(report.unread);
    served.withheld = report.withheld;
    served
}

/// Returns the files of a database of `layout` whose device lost the last write of page `lost`,
/// holding an acknowledged commit, after a checkpoint passed it, and whose log spans segments.
fn with_a_lost_write(seed: u64, client: &Client, layout: Layout, lost: usize) -> (Pid, Files) {
    let mut sim = Sim::new(seed, Config::default());
    setup(&mut sim, client, layout);
    let pid = client.world.lock().unwrap().pages[lost];
    let outcome = sim.run(|rt| drive(rt.clone(), &Host::sim(&rt), client, layout, 40));
    assert_eq!(Outcome::Finished, outcome, "seed {seed}");
    let outcome = sim.run(|rt| {
        let (pager, _) = Pager::open(rt.clone(), &options(layout)).expect("open");
        let mut w = client.world.lock().unwrap();
        w.next_xid += 1;
        let xid = w.next_xid;
        w.writes.insert(xid, vec![(pid, vec![0])]);
        client.ledger.submit(xid);
        let lsn = pager
            .commit(xid, &[pid], |pages| {
                pages[0][HEADER_LEN..][..8].copy_from_slice(&xid.to_le_bytes());
                pages[0][HEADER_LEN + 8..][..8].copy_from_slice(&value(xid, pid, 0).to_le_bytes());
            })
            .expect("the page is sound");
        w.logged.insert(xid, lsn);
        pager.flush_log();
        client.ledger.acknowledge(xid);
        let writes = Match::kind(OpKind::Write)
            .path(NAME)
            .covers(pid.get() * PAGE as u64);
        rt.plan(Plan::new().rule(writes, Action::Lose));
        pager.flush_pages(usize::MAX);
        pager.checkpoint();
    });
    assert_eq!(Outcome::Finished, outcome, "seed {seed}");
    (pid, sim.files())
}

/// The last write of a page lost, then each read of the log an open makes failed for good, alone:
/// an open the failure leaves unarmed names the failed read, and the next open refuses the page,
/// whether or not an earlier open recorded the loss.
#[test]
fn a_page_whose_write_was_lost_is_refused_by_the_open_after_an_unarmed_one() {
    let layout = Layout {
        frames: PAGES * 2,
        segment: 16 * 1024,
        ..PLAIN
    };
    let mut reached = BTreeMap::from([(true, 0), (false, 0)]);
    for seed in 0..adtb_testkit::profile::deep(4) {
        for recorded in [false, true] {
            let client = Client::new();
            let (lost, mut files) = with_a_lost_write(seed, &client, layout, seed as usize % PAGES);
            let world = client.world.lock().unwrap();
            let pages = &world.pages;
            let stale = |f: &Finding| matches!(f, Finding::Page { pid, damage: Damage::Stale { .. } } if *pid == lost);
            let mut sim = Sim::with_files(seed, Config::default(), files.clone());
            let mut reads = BTreeSet::new();
            let outcome = sim.run(|rt| {
                let seen = rt.logged(
                    Match::kind(OpKind::Read).prefixed(&format!("{}/", options(layout).log_dir())),
                );
                let report = inspect(rt, pages, layout, &[]);
                assert!(report.findings.iter().any(stale), "seed {seed}: {lost:?}");
                let at = |op: &adtb_sim::Submitted| Some((op.path()?.to_owned(), op.offset()?));
                reads.extend(seen.entries().iter().filter_map(at));
            });
            assert_eq!(Outcome::Finished, outcome, "seed {seed}");
            if recorded {
                files = sim.files();
            }
            reads.retain(|(path, _)| files.contains_key(path));
            for (path, offset) in reads {
                let case =
                    format!("seed {seed} recorded {recorded}: no read of {path} at {offset}");
                let failed = Match::kind(OpKind::Read).path(&path).covers(offset);
                let mut sim = Sim::with_files(seed, Config::default(), files.clone());
                let mut report = Report::default();
                let outcome = sim.run(|rt| {
                    rt.plan(Plan::new().rule(failed, Action::Fail(IoError::Failed)));
                    report = inspect(rt, pages, layout, &[]);
                });
                assert_eq!(Outcome::Finished, outcome, "{case}");
                if !report.unarmed {
                    assert!(report.open.is_some(), "{case}: the open runs normally");
                    continue;
                }
                assert_eq!(recorded, report.findings.iter().any(stale), "{case}");
                report.damage_allowed = true;
                let next = || inspect_next(sim.files(), pages, layout, &[]);
                let report = judge_served(report, next, &client.ledger, &world);
                let violations: Vec<Violation> = check(&client.ledger, &report)
                    .into_iter()
                    .filter(|v| !report.allows(v))
                    .collect();
                assert_eq!(Vec::<Violation>::new(), violations, "{case}");
                assert_eq!(Some(&None), report.pages.get(&lost), "{case}: {lost:?}");
                *reached.entry(recorded).or_default() += usize::from(report.withheld > Some(0));
            }
        }
    }
    for (recorded, n) in reached {
        let what = format!("unarmed opens holding the stale page, its loss recorded: {recorded}");
        assert_reached(&what, n, 4);
    }
}

/// The last write of a page lost, then each read of the log an open makes failed until the open
/// has read every page into its pool: once the read serves again and the reads are checked, only
/// the page that lost its write is refused, though the pool held it.
#[test]
fn a_page_read_unchecked_is_refused_once_reads_are_checked() {
    let layout = Layout {
        frames: PAGES * 2,
        segment: 16 * 1024,
        ..PLAIN
    };
    let mut reached = 0;
    for seed in 0..adtb_testkit::profile::deep(4) {
        let client = Client::new();
        let (lost, files) = with_a_lost_write(seed, &client, layout, seed as usize % PAGES);
        let pages = client.world.lock().unwrap().pages.clone();
        let logged =
            || Match::kind(OpKind::Read).prefixed(&format!("{}/", options(layout).log_dir()));
        let (mut n, mut most) = (0, 0);
        loop {
            let case = format!("seed {seed}: log read {n}");
            let mut sim = Sim::with_files(seed, Config::default(), files.clone());
            let mut reads = 0;
            let mut refused = None;
            let outcome = sim.run(|rt| {
                let seen = rt.logged(logged());
                rt.arm(logged());
                rt.plan(Plan::new().at(n, Action::Fail(IoError::Failed)));
                let opened = Pager::open(rt.clone(), &options(layout));
                reads = seen.entries().len() as u64;
                rt.disarm();
                rt.plan(Plan::new());
                let Ok((pager, _)) = opened else {
                    return;
                };
                if pager.unarmed().is_some() {
                    let failed = pages.iter().filter_map(|&p| pager.read(p).err());
                    let failed: Vec<PageError> = failed.collect();
                    assert_eq!(Vec::<PageError>::new(), failed, "{case}: served unchecked");
                    assert_eq!(Ok(()), pager.check_reads(), "{case}");
                    let failed = pages.iter().filter_map(|&p| pager.read(p).err());
                    refused = Some(failed.collect::<Vec<_>>());
                }
                pager.close();
            });
            assert_eq!(Outcome::Finished, outcome, "{case}");
            if let Some(refused) = refused {
                assert!(
                    matches!(refused[..], [PageError { pid, damage: Damage::Stale { .. } }] if pid == lost),
                    "{case}: {lost:?} lost its write: {refused:?}"
                );
                reached += 1;
            }
            n += 1;
            most = reads.max(most);
            if n >= most {
                break;
            }
        }
    }
    assert_reached("unarmed opens whose reads are checked later", reached, 4);
}
