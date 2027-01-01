//! Contract: a live bundle has no translation to a version that closes a constructor of a value while
//! a call of it could store a value of that constructor. Whether one could is what a statement of the
//! same text answers on a file that closes it with no bundle live.

use adtb_lang::translate::Pinned as Translation;

use super::*;

/// The writes of a bundle. `LO` and `OLD` stand for values, and `@` for the field of a value that
/// holds the constructor. Row 2 of the file holds `OLD` and row 3 does not.
const WRITES: [&str; 15] = [
    "insert xs { id: 9, n: 0, s: OLD, u: LO }",
    "insert xs { id: 9, n: 0, s: LO, u: LO }",
    "insert xs { id: 9, n: 0, s: if n > 5 then LO else OLD, u: LO }",
    "insert xs { id: 9, n: 0, s: row.s, u: LO }",
    "insert xs row",
    "insert xs from (from r in [row] select X { r with n: 3 })",
    "insert xs from (from x in xs where x.id == 2 select X { x with id: 9 })",
    "insert xs { id: 3, n: 0, s: LO, u: LO } unless conflict on key else update old set X { old with s: OLD }",
    "insert xs { id: 2, n: 0, s: LO, u: LO } unless conflict on key else update old set X { old with n: 7 }",
    "update x in xs where x.id == 2 set X { x with n: 7 }",
    "update x in xs where x.id == 2 set X { x with s: LO }",
    "update x in xs where x.id == 3 set X { x with s: OLD }",
    "update x in xs where x.id == 2 set X { x with u: x.s }",
    "update x in xs where x.s@ == Old set X { x with n: if x.s == OLD then 1 else 2 }",
    "delete x in xs where x.s@ == Old",
];

/// Returns `text` with the values a field of a row holds, each within a value of `V` when `deep`.
fn stated(text: &str, deep: bool) -> String {
    let value = |c: &str| match deep {
        true => format!("V {{ of: {c} }}"),
        false => c.to_owned(),
    };
    text.replace('@', if deep { ".of" } else { "" })
        .replace("OLD", &value("Old"))
        .replace("LO", &value("Lo"))
}

/// Returns whether each of [`WRITES`] passes alone on a file of `log` that then deprecates `S.Old`,
/// its parameters given `Old`.
fn passing(log: &[String], deep: bool) -> Vec<bool> {
    let mut sim = Sim::new(0, Config::default());
    let text = |t: &str| stated(t, deep);
    let rows = "insert xs from [X { id: 2, n: 1, s: OLD, u: LO }, X { id: 3, n: 1, s: LO, u: LO }]";
    migrations::opened(&mut sim, &log[..1], |db| write(db, &[text(rows)]))
        .expect("version 1 opens");
    let passes = migrations::opened(&mut sim, log, |db| {
        let passes = WRITES.iter().map(|write| {
            let write = write.replace("row.s", "OLD").replace("n > 5", "1 > 5");
            let write = text(&write.replace("row", "X { id: 8, n: 1, s: OLD, u: LO }"));
            let mut t = (db.begin(&TxnOptions::default())).expect("a transaction begins");
            let done = t.query_text(&write, &[], &TxnCallOptions::default());
            let passes = match done.map(drop) {
                Ok(()) => true,
                Err(Error::Rejected {
                    reason: RejectReason::NotOpen { .. },
                }) => false,
                Err(e) => panic!("{write}: {e:?}"),
            };
            t.rollback().expect("it rolls back");
            passes
        });
        passes.collect()
    });
    passes.expect("version 2 opens")
}

#[test]
fn a_bundle_is_translated_across_a_closing_unless_it_could_store_a_value_closed() {
    let (mut refused, mut translated) = (0, 0);
    for deep in [false, true] {
        let held = if deep { "V" } else { "S" };
        let first = format!(
            "module app
add module app
add type S = Lo | Old
add type V = {{ of: S }}
add type X = {{ id: I64, n: I64, s: {held}, u: {held} }}
add relation xs : X key id
"
        );
        let log = |close: &str| [first.clone(), format!("module app\n{close}\n")];
        let passes = passing(&log("deprecate S.Old"), deep);
        for (close, state) in [("deprecate", "deprecated"), ("disable", "declared")] {
            let log = log(&format!("{close} S.Old"));
            let replayed = |log: &[String]| {
                let source = adtb_lang::signature::replay(log.iter().map(String::as_str));
                let source = source.expect("the log replays");
                let compiled = source.check().expect("the version checks");
                (source, compiled)
            };
            let (from, to) = (replayed(&log[..1]), replayed(&log));
            let translation =
                Translation::new(from.1.schema(), &from.0, &to.1, &to.0, false).expect("a map");
            for (write, passes) in WRITES.iter().zip(&passes) {
                let item = format!(
                    "txn w (n: I64, row: X) -> I64 = transact\n  {}\n  return 0\n",
                    stated(write, deep)
                );
                let (txn, reads) = pinned::normal(&from.1, &item).expect("the transaction checks");
                let got = match translation.query(&txn, &reads) {
                    Ok(_) => None,
                    Err(Refused::Untranslatable(why)) => Some(why.to_string()),
                    Err(e) => panic!("{item}: {e:?}"),
                };
                let why =
                    format!("across `{close} S.Old`: it writes `S.Old`, which is {state} now");
                assert_eq!((!passes).then_some(why), got, "{item}");
                *(if *passes {
                    &mut translated
                } else {
                    &mut refused
                }) += 1;
            }
        }
    }
    profile::assert_reached("a transaction refused", refused, 1);
    profile::assert_reached("a transaction translated", translated, 1);
}
