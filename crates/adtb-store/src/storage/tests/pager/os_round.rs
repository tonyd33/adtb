//! Crash rounds on real files.

use super::*;

/// The sector and atomic unit of a real device.
const SECTOR: u64 = 4096;

/// Run six rounds of a random workload under `fault` and `shape` on real files, each ending in a
/// crash of the device and a reopen with no faults that is checked as [`crash_rounds`] checks it.
pub(super) fn os_rounds(
    tally: &mut Tally,
    backend: Backend,
    fault: Fault,
    shape: Shape,
    seed: u64,
) {
    const ROUNDS: u64 = 6;
    silence_fatal_panics();
    let layout = Layout {
        log_block: SECTOR as u32,
        ..shape.layout()
    };
    let faults = fault.faults();
    let held = Scratch::new("pager", &format!("{fault:?}-{shape:?}-{seed}"));
    let dir = held.path();
    let client = Client::new();
    create(OsRuntime::new(dir, backend), &client, layout);
    let mut earlier = BTreeSet::new();
    for round in 0..ROUNDS {
        let rt = OsRuntime::with_faults(
            dir,
            backend,
            Faults {
                seed: seed * ROUNDS + round,
                sector: SECTOR,
                atomic_unit: SECTOR,
                ..faults
            },
        );
        let host = Host::seeded(seed * ROUNDS + round);
        let steps = 20 + (host.draw() % 60) as usize;
        let run = panic::catch_unwind(AssertUnwindSafe(|| {
            drive(rt.clone(), &host, &client, layout, steps);
        }));
        if let Err(payload) = run {
            let Some(failure) = payload.downcast_ref::<FatalIo>() else {
                panic::resume_unwind(payload)
            };
            assert_eq!(
                IoError::Failed,
                failure.cause(),
                "seed {seed} round {round}: {failure}"
            );
            tally.failed += 1;
        }
        tally.torn += rt.crash().torn;
        tally.crashes += 1;
        let pages = client.world.lock().unwrap().pages.clone();
        let lost: Vec<Range<Lsn>> = rt
            .lost_writes()
            .into_iter()
            .filter_map(|(path, offset, len)| log_range(&path, offset, len, layout))
            .collect();
        let mut report = inspect(OsRuntime::new(dir, backend), &pages, layout, &lost);
        report.damage_allowed = fault.damages();
        report.earlier.clone_from(&earlier);
        judge(&mut report, &client.ledger, &client.world.lock().unwrap());
        let (allowed, violations): (Vec<Violation>, Vec<Violation>) =
            check(&client.ledger, &report)
                .into_iter()
                .partition(|v| report.allows(v));
        assert_eq!(
            Vec::<Violation>::new(),
            violations,
            "{fault:?} {shape:?} seed {seed} round {round}"
        );
        for v in allowed {
            if let Violation::Lost(x) = v {
                tally.lost.push((seed, round as usize, x));
            }
        }
        earlier.extend(report.lost.iter().copied());
        report.settle(&client.ledger);
        tally.count(&report);
        if report.last() {
            break;
        }
    }
    tally.count_acked(&client, &client.ledger);
}
