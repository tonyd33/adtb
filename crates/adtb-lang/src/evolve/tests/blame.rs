use super::*;
use crate::check::check_schema;
use crate::limit::Spend;
use adtb_testkit::profile::assert_reached;

const TEXT: &str = "module law
add module law
add type T = { id: I64, n: I64, m: I64 }
add relation ts : T key id index (n + 1) index (n * m + n)";

/// Allowances to past the last at which an operator of [`TEXT`] is blamed.
const ALLOWED: usize = 360;

/// Returns why the operator adding `ts` is refused under each allowance, `None` where it is not.
fn refused(start: &Source, m: &MigrationFile) -> Vec<Option<String>> {
    let of = |allowed| {
        let _spend = Spend::of(allowed);
        match start.accept(m, TEXT) {
            Ok(_) => None,
            Err(Failed::Broken(d)) => panic!("{allowed}: {}", d.message),
            Err(Failed::Refused(r)) => {
                assert_eq!([2], r.blame(), "{allowed}");
                r.operators.first().map(|d| d.message.clone())
            }
        }
    };
    (0..ALLOWED).map(of).collect()
}

/// An operator that adds a declaration is refused where checking the declarations whole, the
/// engine's own with them, runs out in that one, naming the same pass, and where it runs out in
/// another the operator applies: at every allowance, past what the operator spends before.
#[test]
fn an_operator_is_blamed_where_checking_its_declaration_whole_runs_out() {
    let m = parse_migration(TEXT, Options::default()).ok();
    let start = Source::new(Vec::new()).expect("an empty source builds");
    let got = refused(&start, &m.expect("the migration parses"));
    let declared = source(&TEXT.replace("add module law\n", "").replace("add ", ""));
    let schema = declared.schema().expect("the declarations build");
    let whole: Vec<Option<String>> = (0..ALLOWED)
        .map(|allowed| {
            let _spend = Spend::of(allowed);
            let found = check_schema(&schema).err().unwrap_or_default();
            let own = found.into_iter().find(|d| d.file == FileId::at(1));
            own.map(|d| d.diag.message)
        })
        .collect();
    let first = |of: &[Option<String>]| of.iter().position(Option::is_some);
    let before = first(&got).zip(first(&whole)).map(|(g, w)| g - w);
    let before = before.expect("the operator is refused, and its declaration");
    assert_eq!(whole[..ALLOWED - before], got[before..]);
    let changes = got.windows(2).filter(|w| w[0] != w[1]).count();
    assert_reached("changes of the refusal", changes, 6);
}
