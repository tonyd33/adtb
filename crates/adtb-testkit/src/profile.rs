//! Sweep sizes by nextest profile: the default run, `quick` for iteration and `deep` for the
//! long sweeps.

use std::ops::Range;

/// How many times its default count a sweep runs under the nextest profile `deep`.
pub const DEEP: u64 = 8;

/// Returns whether the nextest profile `profile` runs.
pub fn is(profile: &str) -> bool {
    std::env::var("NEXTEST_PROFILE").is_ok_and(|p| p == profile)
}

/// Returns `n`, times [`DEEP`] under the nextest profile `deep`.
pub fn deep(n: u64) -> u64 {
    if every_case() { n * DEEP } else { n }
}

/// Returns `n` as [`deep`] sizes it, cut to at most one under the nextest profile `quick`.
pub fn count(n: u64) -> u64 {
    if is("quick") { n.min(1) } else { deep(n) }
}

/// Returns whether every case of a sweep runs, which the nextest profile `deep` asks, sampling the
/// memos as [`sample_memos`] does.
pub fn every_case() -> bool {
    sample_memos();
    is("deep")
}

/// Sample the hits of the front end's memos in this process from now on under the nextest profile
/// `deep`.
///
/// # Panics
///
/// Under `deep`, in a build without the `testing` feature.
pub fn sample_memos() {
    if is("deep") {
        #[cfg(feature = "testing")]
        adtb_lang::sampled::sample_hits();
        #[cfg(not(feature = "testing"))]
        panic!("adtb-testkit is built without `testing`, so no memo can be sampled");
    }
}

/// Returns the seeds from `seeds.start`, as many as [`count`] makes of its length.
pub fn sweep(seeds: Range<u64>) -> Range<u64> {
    seeds.start..seeds.start + count(seeds.end - seeds.start)
}

/// Call `run` on each seed [`sweep`] keeps of `seeds`, then on each further seed of `seeds` while
/// the last call returned `true`, which `run` returns while the seeds run fall short of a floor.
pub fn sweep_until(seeds: Range<u64>, run: &mut dyn FnMut(u64) -> bool) {
    let kept = sweep(seeds.clone());
    draw_until(kept.clone(), kept.end..seeds.end, run);
}

/// Call `run` on each case of `kept`, then on each case of `more` while the last call returned
/// `true`, which `run` returns while the cases run fall short of a floor.
pub fn draw_until<T>(
    kept: impl IntoIterator<Item = T>,
    more: impl IntoIterator<Item = T>,
    run: &mut dyn FnMut(T) -> bool,
) {
    let mut short = true;
    for case in kept {
        short = run(case);
    }
    for case in more {
        if !short {
            return;
        }
        short = run(case);
    }
}

/// Returns `count` scaled from all of `seeds` to the seeds [`sweep`] keeps of them, rounded
/// down to no less than one unless `count` is zero, and `count` itself when [`sweep`] keeps more
/// than `seeds`.
pub fn share(seeds: Range<u64>, count: usize) -> usize {
    let all = seeds.end - seeds.start;
    let kept = sweep(seeds.clone()).end - seeds.start;
    (count * kept.min(all) as usize / all as usize).max(count.min(1))
}

/// Returns `most` of `items` in order, all of them when they are fewer, evenly spread: both ends
/// when `most` is at least two, the first alone when it is one, and none when it is zero.
pub fn spread<T: Copy>(items: &[T], most: u64) -> Vec<T> {
    let len = items.len() as u64;
    if len <= most || most < 2 {
        return items.iter().copied().take(most as usize).collect();
    }
    (0..most)
        .map(|i| items[(i * (len - 1) / (most - 1)) as usize])
        .collect()
}

/// Fail unless a sweep reached the case `what` at least `floor` times.
#[track_caller]
pub fn assert_reached(what: &str, count: usize, floor: usize) {
    assert!(
        count >= floor,
        "{what}: reached {count} times, under the floor of {floor}"
    );
}

#[cfg(test)]
mod tests {
    use super::spread;

    #[test]
    fn a_spread_keeps_order_both_ends_and_at_most_its_count_over_every_small_input() {
        for len in 0..12usize {
            let items: Vec<usize> = (0..len).collect();
            for most in 0..14u64 {
                let got = spread(&items, most);
                let want = len.min(most as usize);
                assert_eq!(want, got.len(), "{len} items, most {most}: {got:?}");
                assert!(
                    got.windows(2).all(|w| w[0] < w[1]),
                    "{len}, {most}: {got:?}"
                );
                if want >= 1 {
                    assert_eq!(Some(&0), got.first(), "{len}, {most}: {got:?}");
                }
                if want >= 2 {
                    assert_eq!(Some(&(len - 1)), got.last(), "{len}, {most}: {got:?}");
                }
            }
        }
    }
}
