//! Crash rounds on the simulator.

use super::next_open::{inspect_next, judge_served};
use super::*;

/// Crash a random workload four times under `fault`, reopening and checking after each: an
/// acknowledged commit the reopen lacks fails the round unless the round accounts for its loss as
/// [`Report::accounts_for`] states.
pub(super) fn crash_rounds(tally: &mut Tally, seed: u64, fault: Fault, layout: Layout) {
    let quiet = lost_write::quiet(layout);
    let faults = Faults {
        geometry: quiet.geometry,
        ..fault.faults()
    };
    let mut sim = Sim::new(
        seed,
        Config {
            faults: quiet,
            ..Config::default()
        },
    )
    .with_trace();
    let client = Client::new();
    setup(&mut sim, &client, layout);
    let world = client.world.clone();
    let lost_writes = RefCell::new(Vec::new());
    let earlier = RefCell::new(BTreeSet::new());
    let out = crash_loop(
        &mut sim,
        seed,
        faults,
        Rounds::new(4, 500, 60_000),
        &mut |r| {
            let c = Client {
                ledger: r.ledger().clone(),
                world: world.clone(),
            };
            let before = r.sim().trace().len();
            r.crash(Box::new(|rt| {
                drive(rt.clone(), &Host::sim(&rt), &c, layout, 400);
            }));
            *lost_writes.borrow_mut() = traced(&r.sim().trace()[before..], "fault lost write")
                .filter_map(|(path, offset, len)| log_range(path, offset, len, layout))
                .collect();
        },
        &mut |rt, ledger| {
            let pages = world.lock().unwrap().pages.clone();
            let mut report = inspect(rt.clone(), &pages, layout, &lost_writes.borrow());
            report.damage_allowed = fault.damages();
            report.earlier.clone_from(&earlier.borrow());
            let next = || {
                let lost = lost_writes.borrow();
                inspect_next(rt.files(), &pages, layout, &lost)
            };
            let report = judge_served(report, next, ledger, &world.lock().unwrap());
            earlier.borrow_mut().extend(report.lost.iter().copied());
            report
        },
    );
    for line in sim.trace().lines() {
        tally.torn += usize::from(line.starts_with("crash torn"));
        tally.failed += usize::from(line.starts_with("fault fail"));
        tally.failed_page_writes += usize::from(
            line.starts_with("fault fail write") && line.contains(&format!(" {NAME:?} ")),
        );
    }
    for (round, v) in out.allowed() {
        if let Violation::Lost(x) = v {
            tally.lost.push((seed, round, *x));
        }
    }
    for round in out.rounds() {
        tally.crashes += usize::from(round.crashed());
        tally.count(round.reopened());
    }
    tally.count_acked(&client, out.ledger());
}
