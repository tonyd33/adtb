use std::cell::Cell;

use super::super::memo::Memo;

const CAP: usize = 2;
const KEYS: u32 = 3;
const STEPS: u32 = 6;

/// One step of a run: a get of `key` whose maker succeeds when `makes`.
#[derive(Clone, Copy, Debug)]
struct Get {
    key: u32,
    makes: bool,
}

/// Returns the keys a memo of [`CAP`] holds after `done`, each get paired with whether it was
/// served: the last [`CAP`] distinct keys of the served gets.
fn held(done: &[(Get, bool)]) -> Vec<u32> {
    let mut keys = Vec::new();
    for &(get, served) in done.iter().rev() {
        if served && !keys.contains(&get.key) && keys.len() < CAP {
            keys.push(get.key);
        }
    }
    keys
}

/// Every run of [`STEPS`] gets over [`KEYS`] keys, each maker succeeding or failing, makes a
/// value exactly when its key is not among the last [`CAP`] distinct keys served, serves the
/// value made for the key, holds nothing a failed make returned, and never holds more than
/// [`CAP`].
#[test]
fn a_memo_makes_a_key_exactly_when_it_is_not_among_the_last_served() {
    let ops = 2 * KEYS;
    let (mut hits, mut remade, mut failed) = (0, 0, 0);
    for run in 0..ops.pow(STEPS) {
        let memo = Memo::new(CAP);
        let mut done: Vec<(Get, bool)> = Vec::new();
        let mut code = run;
        for step in 0..STEPS {
            let get = Get {
                key: code % KEYS,
                makes: (code / KEYS).is_multiple_of(2),
            };
            code /= ops;
            let was_held = held(&done).contains(&get.key);
            let made = Cell::new(false);
            let got = memo.get_or_try_insert(get.key, || {
                made.set(true);
                if get.makes { Ok(get.key * 10) } else { Err(()) }
            });
            let served = was_held || get.makes;
            let want = if served { Ok(get.key * 10) } else { Err(()) };
            assert_eq!(
                want,
                got.map(|v| *v),
                "run {run} step {step}: {get:?} after {done:?}"
            );
            assert_eq!(!was_held, made.get(), "run {run} step {step}: made");
            hits += usize::from(was_held);
            failed += usize::from(!served);
            remade += usize::from(made.get() && done.iter().any(|&(g, s)| s && g.key == get.key));
            done.push((get, served));
            assert_eq!(held(&done).len(), memo.len(), "run {run} step {step}: held");
        }
    }
    assert!(
        hits > 0 && remade > 0 && failed > 0,
        "hits {hits}, makes of an evicted key {remade}, failed makes {failed}"
    );
}
