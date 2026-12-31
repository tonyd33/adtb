use super::*;
use crate::limit::Spend;
use adtb_testkit::profile::assert_reached;

const TEXT: &str = "module law
add module law
add type T = { id: I64, n: I64, m: I64 }
add relation ts : T key id index (n + 1) index (n * m + n)";

/// Allowances tried past the least under which [`TEXT`] applies.
const PAST: usize = 40;

/// A migration is refused for its allowance alone, naming the pass that ran out, under each
/// allowance below one, and applies under each from there, whether an operator or the end ran out.
#[test]
fn a_migration_is_refused_for_its_allowance_alone_under_each_below_the_least_it_applies_in() {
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
    let least = (0..)
        .find(|&allowed| !refused(allowed))
        .expect("an allowance it applies in");
    let past: Vec<usize> = (least..least + PAST)
        .filter(|&allowed| refused(allowed))
        .collect();
    assert_eq!(Vec::<usize>::new(), past, "refused past {least}");
    assert_reached("allowances too small", least, 100);
    assert_reached("passes that ran out", reasons.len(), 2);
}
