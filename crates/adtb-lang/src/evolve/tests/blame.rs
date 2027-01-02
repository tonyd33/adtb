use super::*;
use crate::limit::Spend;
use adtb_testkit::profile::assert_reached;

const TEXT: &str = "module law
add module law
add type T = { id: I64, n: I64, m: I64 }
add relation ts : T key id index (n + 1) index (n * m + n)";

/// Allowances tried past the least under which [`TEXT`] applies.
const PAST: usize = 40;

/// The allowances a search below the least tries, evenly spread, beside the ones it bisects.
const BELOW: usize = 16;

/// A migration is refused for its allowance alone, naming the pass that ran out, under each
/// allowance tried below one, and applies under each of the [`PAST`] from there, whether an
/// operator or the end ran out.
#[test]
fn a_migration_is_refused_for_its_allowance_alone_below_the_least_it_applies_in() {
    let m = parse_migration(TEXT, Options::default()).ok();
    let m = m.expect("the migration parses");
    let start = Source::new(Vec::new()).expect("an empty source builds");
    let mut reasons = BTreeSet::new();
    let mut refused = |allowed: usize| {
        let _spend = Spend::of(allowed);
        let r = match start.migrate(&m, TEXT) {
            Ok(_) => return false,
            Err(Failed::Broken(d)) => panic!("{allowed}: {}", d.message),
            Err(Failed::Refused(r)) => r,
        };
        let rechecked = r.recheck.into_iter().map(|d| d.diag);
        for d in r.operators.into_iter().chain(rechecked) {
            assert_eq!(
                crate::span::DiagKind::Spent,
                d.kind,
                "{allowed}: {}",
                d.message
            );
            reasons.insert(d.message);
        }
        true
    };
    let (mut below, mut least) = (0, 1);
    assert!(refused(below), "no allowance refuses it");
    while refused(least) {
        (below, least) = (least, least * 2);
    }
    while least - below > 1 {
        let mid = below + (least - below) / 2;
        *if refused(mid) { &mut below } else { &mut least } = mid;
    }
    let applied: Vec<usize> = (0..BELOW).map(|i| least * i / BELOW).collect();
    let applied: Vec<usize> = applied.into_iter().filter(|&a| !refused(a)).collect();
    assert_eq!(Vec::<usize>::new(), applied, "applies below {least}");
    let past: Vec<usize> = (least..least + PAST)
        .filter(|&allowed| refused(allowed))
        .collect();
    assert_eq!(Vec::<usize>::new(), past, "refused past {least}");
    assert_reached("allowances too small", least, 100);
    assert_reached("passes that ran out", reasons.len(), 2);
}
