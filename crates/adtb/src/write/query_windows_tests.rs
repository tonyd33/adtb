use super::Durations;

/// Returns the next value of a splitmix64 sequence at `state`.
fn next(state: &mut u64) -> u64 {
    *state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
    let mut z = *state;
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

/// The p99 of a window is at least the duration of nearest rank 99 in 100 and over it by at most
/// a sixteenth of it, and the mean is the floor of the durations' mean, over generated windows of
/// 1 to 400 durations spread over every power of two up to 2^40 microseconds, every 20th window
/// of one duration repeated, whose p99 is exact.
#[test]
fn p99_bounds_the_nearest_rank_value_within_a_sixteenth() {
    let cases = adtb_testkit::profile::sweep(0..2_000);
    let floor = adtb_testkit::profile::share(0..2_000, 100).max(1);
    let mut exact_hits = 0;
    for case in cases {
        let mut state = case;
        let n = 1 + next(&mut state) % 400;
        let mut draw = || {
            let bits = next(&mut state) % 41;
            next(&mut state) % (1 << bits).max(2)
        };
        let mut values: Vec<u64> = if case % 20 == 0 {
            vec![draw(); usize::try_from(n).unwrap()]
        } else {
            (0..n).map(|_| draw()).collect()
        };
        let mut d = Durations::default();
        for &v in &values {
            d.add(v);
        }
        values.sort_unstable();
        let rank = usize::try_from((n * 99).div_ceil(100)).unwrap();
        let exact = values[rank - 1];
        let got = d.p99();
        assert!(
            got >= exact && got - exact <= exact / 16,
            "case {case}: p99 {got} of exact {exact} over {values:?}"
        );
        exact_hits += usize::from(got == exact);
        let sum: u64 = values.iter().sum();
        assert_eq!(sum / n, d.mean(), "case {case}");
    }
    adtb_testkit::profile::assert_reached("a window whose p99 is exact", exact_hits, floor);
}

/// A kept row reads back as the window row it was written from, and a read refuses each change
/// of one of its fields to another kind, to a flag other than 0 or 1, to a key beside an absent
/// flag or to a negative length or count, and a field dropped or added.
#[test]
fn a_kept_window_reads_back_and_any_other_fields_are_refused() {
    use crate::catalog::KeptField as F;
    let row = super::WindowRow {
        query: Some(4),
        fingerprint: *b"abcdefgh",
        plan: None,
        start: 1_000,
        length: 60_000_000,
        calls: 3,
        rows: 7,
        mean: 30_000,
        p99: 60_000,
        serialization_failures: 1,
    };
    let kept = row.kept();
    assert_eq!(Some(&row), super::WindowRow::read(&kept).as_ref());
    let others = [F::Int(2), F::Int(-1), F::Instant(0), F::Text(String::new())];
    // Whether a read takes each field of the kept row, in order, changed to each of `others`.
    let takes: [[bool; 4]; 12] = [
        [false, false, false, false], // the flag of `query`, present
        [true, true, false, false],   // the key of `query`
        [true, true, false, false],   // the fingerprint
        [false, false, false, false], // the flag of `plan`, absent
        [false, false, false, false], // the key of `plan`, beside an absent flag
        [false, false, true, false],  // the start
        [true, false, false, false],  // the length
        [true, false, false, false],  // the calls
        [true, false, false, false],  // the rows
        [true, false, false, false],  // the mean
        [true, false, false, false],  // the p99
        [true, false, false, false],  // the serialization failures
    ];
    assert_eq!(takes.len(), kept.len());
    let mut refused = 0;
    for (at, field) in takes.iter().enumerate() {
        for (other, &taken) in others.iter().zip(field) {
            let mut changed = kept.clone();
            changed[at] = other.clone();
            let read = super::WindowRow::read(&changed);
            assert_eq!(taken, read.is_some(), "field {at} as {other:?}");
            refused += usize::from(read.is_none());
        }
    }
    assert_eq!(None, super::WindowRow::read(&kept[..11]), "a field dropped");
    let mut added = kept;
    added.push(F::Int(0));
    assert_eq!(None, super::WindowRow::read(&added), "a field added");
    adtb_testkit::seeds::assert_reached("a refused change of a field", refused, 12);
}
