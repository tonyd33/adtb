//! Contract: two runs that differ only in the keys the generator drew for them compare equal, and
//! runs whose rows hold their keys otherwise do not.

use adtb_testkit::Rng;
use adtb_testkit::profile::{assert_reached, sweep};

use super::*;

/// The rows of a run, each at its place.
type Rows = Vec<(Place, Value)>;

/// The keys a run draws from, few enough that rows share them and hold them alike.
const KEYS: u64 = 5;

fn key(n: u64) -> Uuid {
    let mut b = [7; 16];
    b[8..].copy_from_slice(&n.to_be_bytes());
    b
}

fn drawn(rng: &mut Rng) -> Rows {
    let value = |rng: &mut Rng| match rng.below(3) {
        0 => Value::Int(rng.below(2) as i64),
        _ => Value::Uuid(key(rng.below(KEYS))),
    };
    (0..2 + rng.below(6))
        .map(|_| {
            let fields = (0..=rng.below(2)).map(|_| value(rng)).collect();
            let place = Place {
                operation: rng.below(2) as usize,
                item: 0,
            };
            (place, Value::Record(fields))
        })
        .collect()
}

fn replaced(v: &Value, f: &mut dyn FnMut(Uuid) -> Uuid) -> Value {
    match v {
        Value::Uuid(u) => Value::Uuid(f(*u)),
        Value::Record(vs) => Value::Record(vs.iter().map(|v| replaced(v, f)).collect()),
        v => v.clone(),
    }
}

/// Returns the canonical rows of a run, sorted as an unordered result compares.
fn canon(rows: &Rows, given: &BTreeSet<Uuid>) -> Vec<String> {
    let at: Vec<(Place, &Value)> = rows.iter().map(|(p, v)| (*p, v)).collect();
    let ranks = Ranks::of(&at, given);
    let mut out: Vec<String> = (at.iter())
        .map(|(p, v)| format!("{p:?} {}", ranks.canon(v)))
        .collect();
    out.sort();
    out
}

#[test]
fn runs_compare_equal_exactly_up_to_a_renaming_of_their_generated_keys() {
    let none = BTreeSet::new();
    let (mut shared, mut given) = (0, 0);
    let seeds = sweep(0..400);
    let runs = (seeds.end - seeds.start) as usize;
    for seed in seeds {
        let mut rng = Rng::new(seed);
        let rows = drawn(&mut rng);
        let mut names: Vec<u64> = (0..KEYS).collect();
        for i in (1..names.len()).rev() {
            names.swap(i, rng.below(i as u64 + 1) as usize);
        }
        let mut other: Rows = (rows.iter())
            .map(|(p, v)| {
                let mut name = |u: Uuid| key(10 + names[usize::from(u[15])]);
                (*p, replaced(v, &mut name))
            })
            .collect();
        other.reverse();
        assert_eq!(
            canon(&rows, &none),
            canon(&other, &none),
            "seed {seed}: {rows:?}"
        );

        let mut held: BTreeMap<Uuid, usize> = BTreeMap::new();
        for (_, v) in &rows {
            replaced(v, &mut |u| {
                *held.entry(u).or_default() += 1;
                u
            });
        }
        if let Some((twice, _)) = held.iter().find(|(_, n)| **n > 1) {
            shared += 1;
            let mut first = true;
            let split: Rows = (rows.iter())
                .map(|(p, v)| {
                    let mut once = |u: Uuid| {
                        if u == *twice && std::mem::take(&mut first) {
                            key(99)
                        } else {
                            u
                        }
                    };
                    (*p, replaced(v, &mut once))
                })
                .collect();
            assert_ne!(
                canon(&rows, &none),
                canon(&split, &none),
                "seed {seed}: one key in two places is two keys in {split:?}"
            );
        }
        let keys: BTreeSet<Uuid> = held.keys().copied().collect();
        if let Some(least) = keys.first() {
            given += 1;
            let mut swap = |u: Uuid| if u == *least { key(99) } else { u };
            let swapped: Rows = (rows.iter())
                .map(|(p, v)| (*p, replaced(v, &mut swap)))
                .collect();
            let all = &keys | &BTreeSet::from([key(99)]);
            assert_ne!(
                canon(&rows, &all),
                canon(&swapped, &all),
                "seed {seed}: a given key compares by value in {rows:?}"
            );
            let hex: String = least.iter().map(|b| format!("{b:02x}")).collect();
            let word = [(0, 8), (8, 12), (12, 16), (16, 20), (20, 32)].map(|(a, b)| &hex[a..b]);
            let stated = stated(&format!("get(uuid(\"{}\")) é", word.join("-")));
            assert_eq!(BTreeSet::from([*least]), stated, "seed {seed}");
            assert_ne!(
                canon(&rows, &stated),
                canon(&swapped, &stated),
                "seed {seed}: a key the text states and one run alters compares by value in {rows:?}"
            );
        }
    }
    assert_reached("runs holding a key twice", shared, runs / 2);
    assert_reached("runs holding a given key", given, runs / 2);
}
