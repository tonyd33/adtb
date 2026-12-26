//! Kernel forms the conformance runner cannot reach: a given caller, and history the reference
//! does not evaluate.

extern crate adtb_heap_cap as _;

use adtb_reference::{Abort, Value};
use adtb_testkit::fixture::*;

fn fixture() -> Fixture {
    Fixture::new(
        "type User = { id: Key users, name: Text }\nrelation users : User key id generate sequence",
    )
}

#[test]
fn caller_is_the_given_principal() {
    let f = fixture();
    let items = adtb_lang::parse::parse_adhoc("caller", adtb_lang::parse::Options::default())
        .ok()
        .unwrap();
    let adhoc = adtb_lang::check::check_adhoc(f.compiled(), &items, &Default::default()).unwrap();
    let anon = Value::Ctor(2, Vec::new());
    assert_eq!(
        Ok(anon.clone()),
        f.interp()
            .with_caller(anon)
            .eval(adhoc.terms(), adhoc.items()[0], &[])
    );
}

#[test]
fn at_needs_history() {
    let f = fixture();
    let got = f.eval_with(
        "at instant t { from u in users select u }",
        &[("t", "Instant", Value::Instant(0))],
    );
    assert_eq!(
        Err(Abort::NotYet(
            "`at` reads history, and this database value has none".to_string()
        )),
        got
    );
}
