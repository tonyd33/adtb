//! What an expiry of the retention window's record keeps, against a model of its entries.

use adtb_sim::{Config, Sim};
use adtb_testkit::seeds::{assert_reached, share, sweep};
use std::ops::Range;

use super::Rng;
use crate::mvcc::past::{Commit, Marker, Past};
use crate::mvcc::{Snapshot, Xid};
use crate::storage::{Life, Lsn, Options, Pager, Position};
use crate::test_world::finished;

const SECOND: u64 = 1_000_000_000;
const START: u64 = 1_798_500_000 * SECOND;

/// Returns an LSN at a drawn place of a drawn 4 GiB of log, near its end half the time.
fn lsn(rng: &mut Rng) -> u64 {
    let low = if rng.below(2) == 0 {
        rng.below(1 << 32)
    } else {
        (1 << 32) - 1 - rng.below(1 << 24)
    };
    (rng.below(5) << 32) + low
}

/// Space: seeds x 60 commits at rising positions over 20 GiB of log and rising times, each with
/// its marker, expired at drawn cutoffs. After each expiry the record holds the commits, their
/// times and the markers at or after the cutoff and no other, and a read at a position or a time
/// finds the latest marker of those at or before it.
#[test]
fn an_expiry_keeps_what_the_window_holds_and_forgets_the_rest_at_every_position() {
    const SEEDS: Range<u64> = 0..8;
    let (mut kept, mut forgotten) = (0, 0);
    for seed in sweep(SEEDS) {
        let mut rng = Rng(seed + 1);
        let mut lsns: Vec<u64> = (0..60).map(|_| lsn(&mut rng)).collect();
        lsns.sort_unstable();
        lsns.dedup();
        let mut sim = Sim::new(seed, Config::default());
        finished(&mut sim, |rt| {
            let options = Options {
                page_size: 4096,
                pool_frames: 64,
                max_pages: 4096,
                ..Options::new("past.adt")
            };
            let pager = Pager::create(rt, &options).expect("create");
            let past = Past::create(&pager, 9).expect("create the record");
            let mut time = START;
            let mut held: Vec<(Xid, Marker)> = Vec::new();
            for (i, &at) in lsns.iter().enumerate() {
                time += rng.below(3 * SECOND);
                let xid = Xid::from_raw(i as u64 + 1);
                let next = Xid::from_raw(i as u64 + 2);
                let at = Position {
                    epoch: 1 + i as u64 / 40,
                    lsn: Lsn::from_raw(at),
                    life: Life::from_le_bytes((i as u64).to_le_bytes()),
                };
                let marker = Marker {
                    at,
                    time,
                    snapshot: Snapshot::new(next, next, Vec::new()),
                };
                past.record_commit(&pager, xid, time).expect("a commit");
                past.record_position(&pager, Commit { xid, at, time })
                    .expect("a position");
                past.record_marker(&pager, &marker).expect("a marker");
                held.push((xid, marker));
                if rng.below(4) > 0 {
                    continue;
                }
                let cutoff = time - rng.below(30 * SECOND);
                past.expire(&pager, cutoff, &mut || true).expect("expire");
                let before = held.len();
                held.retain(|(_, m)| m.time >= cutoff);
                forgotten += before - held.len();
                kept += held.len();
                let what = format!("seed {seed}: expired at {cutoff} after {at:?}");
                let latest: Vec<Marker> = held.iter().rev().map(|(_, m)| m.clone()).collect();
                assert_eq!(Ok(latest), past.markers(&pager), "{what}");
                let commits = past.commits(&pager).expect("the commits");
                let listed: Vec<_> = commits.iter().map(|c| (c.at, c.time)).collect();
                let expected: Vec<_> = held.iter().map(|(_, m)| (m.at, m.time)).collect();
                assert_eq!(expected, listed, "{what}");
                for (i, (xid, m)) in held.iter().enumerate() {
                    let recorded = past.committed_at(&pager, *xid);
                    assert_eq!(Ok(Some(m.time)), recorded, "{what}: commit {xid:?}");
                    let below = Position {
                        lsn: Lsn::from_raw(m.at.lsn.get() - 1),
                        ..m.at
                    };
                    let earlier = i.checked_sub(1).map(|i| held[i].1.clone());
                    assert_eq!(Ok(Some(m.clone())), past.marker_at(&pager, m.at), "{what}");
                    assert_eq!(Ok(earlier), past.marker_at(&pager, below), "{what}");
                    let by_time = held.iter().rfind(|(_, o)| o.time <= m.time);
                    let by_time = by_time.map(|(_, m)| m.clone());
                    let found = past.marker_by_time(&pager, m.time);
                    assert_eq!(Ok(by_time), found, "{what}");
                }
            }
        });
    }
    assert_reached("markers kept", kept, share(SEEDS, 500));
    assert_reached("markers forgotten", forgotten, share(SEEDS, 200));
}
