use std::collections::BTreeSet;
use std::task::Waker;

use adtb_sim::{Config, Outcome, Sim};
use adtb_testkit::profile::assert_reached;

use super::super::{Waits, Xid};

/// Over drawn waits and calls within calls, a wait is refused exactly when the transaction waited
/// for waits for the waiter, by one step or by several, whatever other cycles there are.
#[test]
fn a_wait_is_refused_as_the_closure_of_the_drawn_waits_and_calls_says() {
    const OF: usize = 6;
    let mut state = 11_u64;
    let mut draw = |n: usize| {
        state = state
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1);
        (state >> 33) as usize % n
    };
    let (mut refused, mut branched, mut apart) = (0, 0, 0);
    let outcome = Sim::new(1, Config::default()).run(|rt| {
        for round in 0..1000 {
            let waits = Waits::new(rt.clone());
            let ids: Vec<Xid> = (0..OF).map(|n| Xid::from_raw(100 + n as u64)).collect();
            for x in &ids {
                waits.started_tested(*x);
            }
            let mut edges: BTreeSet<(usize, usize)> = BTreeSet::new();
            let mut waiting = BTreeSet::new();
            for _ in 0..12 {
                let (from, to) = (draw(OF), draw(OF));
                if from == to {
                    continue;
                }
                match draw(4) {
                    0 | 1 => {
                        waits.calls(ids[from], ids[to]);
                        edges.insert((from, to));
                    }
                    2 if !waiting.contains(&from) => {
                        waits.returned(ids[from], ids[to]);
                        edges.remove(&(from, to));
                    }
                    _ if !waiting.contains(&from) && !edges.contains(&(from, to)) => {
                        let mut reach = vec![vec![false; OF]; OF];
                        for &(a, b) in &edges {
                            reach[a][b] = true;
                        }
                        for via in 0..OF {
                            for a in 0..OF {
                                for b in 0..OF {
                                    reach[a][b] |= reach[a][via] && reach[via][b];
                                }
                            }
                        }
                        let got = waits.watch(Some(ids[from]), ids[to], 1, Waker::noop());
                        let at = format!("round {round}: {from} for {to} over {edges:?}");
                        let with = got.err().map(|conflict| conflict.with);
                        assert_eq!(reach[to][from], with.is_some(), "{at}");
                        let path: Vec<usize> = (with.iter().flatten())
                            .map(|x| ids.iter().position(|id| id == x).expect("drawn"))
                            .collect();
                        for (a, b) in path.iter().zip(path.iter().skip(1).chain([&from])) {
                            assert!(edges.contains(&(*a, *b)), "{at}: {path:?}");
                        }
                        assert!(path.first().is_none_or(|first| *first == to), "{at}");
                        refused += usize::from(reach[to][from]);
                        let cycle = |n: usize| reach[n][n] && !reach[n][from];
                        apart += usize::from((0..OF).any(|n| reach[to][n] && cycle(n)));
                        let calls = edges.iter().filter(|(a, _)| *a == to).count();
                        branched += usize::from(reach[to][from] && calls > 1);
                        if !reach[to][from] {
                            edges.insert((from, to));
                            waiting.insert(from);
                        }
                    }
                    _ => {}
                }
            }
        }
    });
    assert_eq!(Outcome::Finished, outcome);
    assert_reached("a refused wait", refused, 20);
    assert_reached("a refusal past a caller of several", branched, 20);
    assert_reached("a cycle that does not hold the waiter", apart, 20);
}
