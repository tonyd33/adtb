use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::task::{Wake, Waker};

use adtb_testkit::{Rng, profile};

use super::{Admission, Allotment, Budget, Declined, Whose};

struct Told(AtomicBool);

impl Wake for Told {
    fn wake(self: Arc<Told>) {
        self.0.store(true, Ordering::Relaxed);
    }
}

/// Contract: of messages decoded at once, however their steps interleave and whichever clients go,
/// each is decoded whole, its connection told when it can go on. While a role waits in line each other
/// role has one turn at most, and while a connection does each other of its role.
#[test]
fn messages_decoded_at_once_are_each_decoded_whole_and_wait_one_turn_of_each_other() {
    const MOST: u64 = 24 << 20;
    let bytes = 16 << 20;
    let budget = Budget::bounded(bytes, Admission { entries: 64, bytes });
    let (mut waited, mut gone, mut behind) = (0, 0, 0);
    for seed in 0..profile::deep(200) {
        let mut rng = Rng::new(seed);
        let told: BTreeMap<Whose, Arc<Told>> = (0..3i64)
            .flat_map(|role| (0..=role as u64 * 2).map(move |n| (role, 10 * role as u64 + n)))
            .map(|whose| (whose, Arc::new(Told(AtomicBool::new(true)))))
            .collect();
        let all: Vec<Whose> = told.keys().copied().collect();
        let mut decoded: Vec<_> = (0..30)
            .map(|_| {
                let whose = *rng.pick(&all);
                let room = Allotment::new(
                    &budget,
                    whose.0,
                    whose.1,
                    &Waker::from(told[&whose].clone()),
                );
                room.admit();
                (room, rng.below(MOST), 0)
            })
            .collect();
        let mut turns: BTreeMap<(Whose, Whose), usize> = BTreeMap::new();
        let mut roles: BTreeMap<(i64, i64), usize> = BTreeMap::new();
        while !decoded.is_empty() {
            let can = |at: &usize| told[&decoded[*at].0.whose].0.load(Ordering::Relaxed);
            let runs: Vec<usize> = (0..decoded.len()).filter(can).collect();
            assert!(!runs.is_empty(), "seed {seed}: none is told");
            let goes = rng.below(50) == 0;
            let at = match goes {
                true => rng.below(decoded.len() as u64) as usize,
                false => *rng.pick(&runs),
            };
            let (room, size, taken) = &mut decoded[at];
            let (whose, placed) = (room.whose, room.placed.get());
            let mut done = goes;
            if !goes && room.waits() {
                behind += usize::from(!placed);
                let others = decoded.iter().filter(|(r, ..)| r.whose == whose);
                let stuck = others.fold(true, |stuck, (r, ..)| stuck & r.waits());
                told[&whose].0.store(!stuck, Ordering::Relaxed);
                continue;
            }
            if !goes {
                let step = (1 << 20).min(*size - *taken);
                *taken += step;
                match room.take(step as usize) {
                    Ok(()) => done = taken == size,
                    Err(Declined::Overloaded) => {
                        (*taken, waited) = (0, waited + 1);
                    }
                    Err(e) => panic!("seed {seed}: {e:?}"),
                }
            }
            if !done {
                continue;
            }
            gone += usize::from(goes && placed);
            let (room, ..) = decoded.swap_remove(at);
            let led = room.leads(&budget.decoding());
            drop(room);
            let line = budget.decoding().line.clone();
            let line: BTreeSet<Whose> = line.into_iter().map(|(of, _)| of).collect();
            turns.retain(|(waits, _), _| line.contains(waits));
            roles.retain(|(waits, _), _| line.iter().any(|of| of.0 == *waits));
            if !led {
                continue;
            }
            turns.retain(|(waits, _), _| *waits != whose);
            roles.retain(|(waits, _), _| *waits != whose.0);
            for of in line.iter().filter(|of| of.0 == whose.0 && **of != whose) {
                let had = turns.entry((*of, whose)).or_default();
                *had += 1;
                assert!(*had <= 1, "seed {seed}: {whose:?} before {of:?}");
            }
            let waits: BTreeSet<i64> = line.iter().map(|of| of.0).collect();
            for role in waits.into_iter().filter(|role| *role != whose.0) {
                let had = roles.entry((role, whose.0)).or_default();
                *had += 1;
                assert!(*had <= 1, "seed {seed}: role {} before {role}", whose.0);
            }
        }
    }
    profile::assert_reached("messages that waited", waited, 50);
    profile::assert_reached("messages behind their connection's", behind, 50);
    profile::assert_reached("clients gone while they waited", gone, 10);
}
