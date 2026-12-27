use adtb_lang::ids::engine_ctor as k;
use adtb_lang::schema::{Schema, ctor};
use adtb_lang::types::{Base, Ty};
use adtb_wire::wire::{Type, Writer};

use adtb_sim::SimRuntime;
use adtb_testkit::process;
use std::task::Waker;

use super::super::store;
use super::super::task::{Observation, Task, TaskOptions};
use super::{Completion, Now, RequestId, RequestRow};
use crate::api::wire::described;
use crate::api::{Error, Log, Position, RejectReason, Unreturned};
use crate::catalog::testing::{Sample, Sampled};
use crate::catalog::{Codec, engine_schema};
use crate::exec::Val;
use crate::key::Value;
use crate::runtime::Threads as _;
use crate::test_world::api::query;
use crate::test_world::open;

fn row(reply: Vec<u8>) -> RequestRow {
    RequestRow {
        client: [7; 16],
        number: 5,
        call: [8; 32],
        position: Position {
            epoch: 2,
            lsn: 4096,
        },
        attempts: 3,
        committed: 1_000,
        reply: Some(reply),
    }
}

/// Returns the reply holding `rows` of wire type `ty`.
fn typed(ty: Type, rows: &[&[u8]]) -> Vec<u8> {
    let mut w = Writer::new();
    w.uvarint(1);
    w.fixed(&described(ty, false).unwrap());
    w.list(rows, |w, row| w.bytes(row));
    w.into_bytes()
}

/// Returns the rows of the resend of `reply` as a call taking `types` returns them.
fn resent(reply: Vec<u8>, types: Vec<Ty>, fixed: bool) -> Result<Vec<Vec<Val>>, Error> {
    let schema = engine_schema();
    let now = Now {
        schema: &schema,
        types,
        fixed,
    };
    let results = row(reply).results(&now)?;
    Ok(results.iter().map(|r| r.left().to_vec()).collect())
}

#[track_caller]
fn refused(why: Unreturned, reply: Vec<u8>, types: Vec<Ty>, fixed: bool) {
    let reason = RejectReason::RequestCommitted {
        position: row(Vec::new()).position,
        unreturned: why,
    };
    assert_eq!(Err(Error::rejected(reason)), resent(reply, types, fixed));
}

#[test]
fn a_reply_cut_short_or_run_on_is_refused_as_damaged() {
    let int = || vec![Ty::Base(Base::I8)];
    assert_eq!(Ok(Vec::new()), resent(vec![0], Vec::new(), false));
    let whole = typed(Type::I8, &[&[4]]);
    let read = resent(whole.clone(), int(), true);
    assert_eq!(Ok(vec![vec![Val::Int(4)]]), read);
    assert_eq!(None, row(whole.clone()).damage());
    for len in 0..whole.len() {
        refused(Unreturned::Damaged, whole[..len].to_vec(), int(), false);
    }
    refused(
        Unreturned::Damaged,
        [&whole[..], &[0]].concat(),
        int(),
        false,
    );
}

/// Returns the rows of `task` and the position it committed at.
fn answered(rt: &SimRuntime, task: &Task<SimRuntime>) -> Result<(Vec<Val>, Position), Error> {
    task.supply(usize::MAX);
    let mut rows = Vec::new();
    loop {
        match task.observe(Waker::noop()) {
            Observation::Pending => rt.yield_now(),
            Observation::Layout(_) => {}
            Observation::Batch(b) => rows.extend(b.rows().unwrap().iter().cloned()),
            Observation::End => task.drained(),
            Observation::Done(Completion::Committed { position, .. }) => {
                return Ok((rows, position));
            }
            Observation::Done(Completion::Failed(e)) => return Err(e),
            Observation::Done(done) => panic!("a write commits: {done:?}"),
        }
    }
}

/// A resend of a request whose stored reply is damaged is told that the request committed, each
/// time, and `verify` names the row and no other.
#[test]
fn a_damaged_reply_is_named_by_verify_and_a_resend_told_that_it_committed() {
    let log = Log::new([
        "module w\nadd module w\nadd type T = { id: Key ts, n: I64 }\nadd relation ts : T key id generate sequence\n",
    ]);
    process::once(1, |rt| {
        let db = open::opened(&rt, open::FILE, &log, &open::options(1));
        let owner = db.role_authority().session("owner").unwrap();
        let send = |n: u64| {
            let opts = TaskOptions {
                request: Some(RequestId::new([7; 16], n).unwrap()),
                ..TaskOptions::default()
            };
            let text = "transact\n  let t = insert w::ts { n: 1 }\n  return t.n";
            answered(&rt, &owner.submit_text(text, &[], opts).unwrap())
        };
        let (rows, _) = send(1).unwrap();
        assert_eq!(vec![Val::Int(1)], rows);
        let (_, position) = send(2).unwrap();
        assert_eq!(Vec::<String>::new(), query(&db, "verify"));
        let e = db.tested();
        let e = e.enter().unwrap();
        let codec = Codec::<RequestRow>::new(e.schema());
        store::run(&e, true, &mut |e, tx, _, changes| {
            for held in e.db.relation_rows(tx, codec.relation(), None).unwrap() {
                let mut row = codec.decode_val(e.schema(), &held).unwrap();
                if row.number == 2 {
                    changes.delete(codec.relation(), held);
                    row.reply.as_mut().unwrap().pop();
                    changes.insert(codec.relation(), row.value(&codec));
                }
            }
            Ok(())
        })
        .unwrap();
        for _ in 0..2 {
            let reason = RejectReason::RequestCommitted {
                position,
                unreturned: Unreturned::Damaged,
            };
            assert_eq!(Err(Error::rejected(reason)), send(2));
        }
        assert_eq!(rows, send(1).unwrap().0);
        let named = query(&db, "verify");
        let row = "catalog::requests client 07070707070707070707070707070707, number 2: its reply does not decode";
        assert_eq!(1, named.len(), "{named:?}");
        assert!(named[0].contains(row), "{named:?}");
    });
}

#[test]
fn a_reply_is_refused_where_the_call_takes_another_type_or_its_zone_rules_changed() {
    let retyped = Unreturned::Retyped;
    let long = || vec![Ty::Base(Base::I64)];
    let reply = typed(Type::I8, &[&[4]]);
    assert_eq!(
        Ok(vec![vec![Val::Int(4)]]),
        resent(reply.clone(), long(), false)
    );
    refused(retyped, reply.clone(), long(), true);
    refused(retyped, reply, Vec::new(), true);
    let mut zoned = Writer::new();
    zoned.i64(0);
    zoned.text("UTC").unwrap();
    zoned.i32(3600);
    refused(
        Unreturned::ZoneRulesChanged,
        typed(Type::ZonedDateTime, &[&zoned.into_bytes()]),
        vec![Ty::Base(Base::ZonedDateTime)],
        false,
    );
}

impl Sampled for RequestRow {
    fn samples(_: &Schema) -> Vec<Sample<RequestRow>> {
        let row = |number, reply| RequestRow {
            number,
            reply,
            ..row(Vec::new())
        };
        let stored = |number: i64, reply| {
            vec![
                ("client", Value::Bytes(vec![7; 16])),
                ("number", Value::I64(number)),
                ("call", Value::Bytes(vec![8; 32])),
                (
                    "position",
                    Value::Record(vec![Value::I64(2), Value::I64(4096)]),
                ),
                ("attempts", Value::I32(3)),
                ("committed", Value::Instant(1_000)),
                ("reply", reply),
            ]
        };
        let some = Value::Sum {
            ctor: ctor::SOME,
            fields: vec![Value::Bytes(vec![1, 2])],
        };
        let none = Value::Sum {
            ctor: ctor::NONE,
            fields: Vec::new(),
        };
        vec![
            (k::REQUEST, stored(5, some), row(5, Some(vec![1, 2]))),
            (k::REQUEST, stored(4, none), row(4, None)),
        ]
    }
}
