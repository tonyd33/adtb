use adtb_lang::ids::Stored;
use std::collections::BTreeSet;

use adtb_lang::ids::CatCtorId;
use adtb_sim::{Config, Sim, SimRuntime};
use adtb_testkit::process::finished;

use crate::catalog::Reading;
use crate::catalog::roots_heap::SeenRow;
use crate::heap::Heap;
use crate::key::{OrderKey, Value};
use crate::mvcc::{Scope, Transactions, Xid};
use crate::runtime::Runtime;
use crate::test_world::options;
use adtb_store::storage::{Damage, Pager, Pid};

use super::super::Rot;
use super::super::deployment::{Fact, Mark, Origin};
use super::super::ids::{CatConstraintId, CatFieldId, CatIndexId, CatRelId};
use super::super::kept::{KeptField, KeptRow};
use super::super::readers::Kind;
use super::super::roots;
use super::super::roots::RootsRow;
use super::super::{Abandoning, Catalog, Error, LARGE, ROOTS};

/// Insert `row`, unadmitted, into the roots heap `roots` as transaction `x`.
fn insert_row<R: Runtime>(
    pager: &Pager<R>,
    txns: &Transactions<R>,
    roots: &Heap,
    x: Xid,
    row: &[Value],
) -> Result<(), Error> {
    let mut judge = txns.judge_now(pager, roots.id().get());
    roots
        .insert_pruning(pager, x, row, &mut judge)
        .kept(&Abandoning(()))?;
    Ok(())
}

fn int(n: i64) -> Value {
    Value::I64(n)
}

fn text(t: &str) -> Value {
    Value::Text(t.into())
}

fn sum(ctor: u32, fields: Vec<Value>) -> Value {
    Value::Sum { ctor, fields }
}

/// Returns a damaged row of each roots constructor other than `Kept` with a field that can hold a
/// bad value, with its refusal.
fn damaged() -> Vec<(Value, Rot)> {
    let held = |dropped: i64| vec![int(dropped), text("m"), text("n"), text("b")];
    let key_bytes = Value::Bytes(vec![1, 2, 3]);
    let held_key = [held(1), vec![int(5), int(6), key_bytes]].concat();
    vec![
        (
            sum(0, vec![int(1), int(0), int(3), int(7), int(4), int(-7)]),
            Rot::NegativeId(-7),
        ),
        (sum(1, vec![int(5), int(-7)]), Rot::NegativeId(-7)),
        (
            sum(2, vec![int(9), Value::Bytes(Vec::new())]),
            Rot::OrderKey(Vec::new()),
        ),
        (sum(3, vec![int(-2), text("")]), Rot::NegativeId(-2)),
        (
            sum(
                4,
                vec![int(1), int(0), int(2), int(7), int(1 << 40), int(8)],
            ),
            Rot::HeapIdWide(1 << 40),
        ),
        (sum(5, vec![int(1), int(-4), int(7)]), Rot::NegativeId(-4)),
        (
            sum(6, [held(-1), vec![int(3)]].concat()),
            Rot::NegativeId(-1),
        ),
        (
            sum(7, [held(1), vec![int(-3)]].concat()),
            Rot::NegativeId(-3),
        ),
        (
            sum(8, [held(1), vec![int(-3)]].concat()),
            Rot::NegativeId(-3),
        ),
        (
            sum(9, held_key.clone()),
            Rot::PendingRow {
                ctor: 9,
                fields: held_key,
            },
        ),
        (sum(10, vec![int(-5), text("r")]), Rot::NegativeId(-5)),
        (
            sum(13, vec![int(1), int(2), int(2), text("t")]),
            Rot::Origin(2),
        ),
    ]
}

/// Returns, for each reader of the roots heap, its refusal of a catalog whose roots heap holds a
/// committed row `row` beside the rows the catalog wrote.
fn readers_of(seed: u64, row: &Value) -> Vec<(&'static str, Option<Error>)> {
    let mut out = Vec::new();
    let mut sim = Sim::new(seed, Config::default());
    finished(&mut sim, |rt: SimRuntime| {
        let pager = Pager::create(rt.clone(), &options(64)).expect("create");
        let (catalog, txns) = Catalog::create(rt.clone(), &pager).expect("the catalog");
        let commit = |txns: &Transactions<SimRuntime>| {
            let begun = txns.begin(&pager).expect("a transaction");
            insert_row(
                &pager,
                txns,
                catalog.roots.heap(),
                begun.xid(),
                std::slice::from_ref(row),
            )
            .expect("the row is written");
            txns.commit(&pager, begun).expect("the commit").done();
        };
        commit(&txns);
        out.push((
            "retained",
            catalog
                .retained(&mut Reading::default(), &pager, &txns)
                .err(),
        ));
        out.push((
            "kept",
            catalog.kept(&mut Reading::default(), &pager, &txns).err(),
        ));
        out.push((
            "deployed",
            catalog
                .deployed(&mut Reading::default(), &pager, &txns)
                .err(),
        ));
        let begun = txns.begin(&pager).expect("a transaction");
        let hold = txns.take(Scope::Every).expect("the hold");
        let w = super::super::Writer::new(&hold, begun.xid());
        let replaced = catalog.replace_kept(&pager, &txns, w, 339, "g", &[]);
        drop(hold);
        txns.abort(&pager, begun).expect("the abort");
        out.push(("replace_kept", replaced.err()));
        drop(txns);
        out.push(("open", Catalog::open(rt, &pager).err()));
    });
    out
}

#[test]
fn every_reader_refuses_a_roots_row_holding_a_value_its_constructor_refuses() {
    let rows = damaged();
    assert_eq!(12, rows.len());
    let readers = ["retained", "kept", "deployed", "replace_kept", "open"];
    let mut want = Vec::new();
    let mut got = Vec::new();
    for (seed, (row, rot)) in (1..).zip(rows) {
        got.push((row.clone(), readers_of(seed, &row)));
        let refusals = readers
            .into_iter()
            .map(|r| (r, Some(Error::Corrupt(rot.clone()))))
            .collect();
        want.push((row, refusals));
    }
    let blob = sum(
        14,
        vec![
            int(339),
            text("g"),
            int(0),
            int(1),
            Value::Bytes(Vec::new()),
        ],
    );
    got.push((blob.clone(), readers_of(20, &blob)));
    let refusals = readers
        .into_iter()
        .map(|r| {
            (
                r,
                (r == "kept").then_some(Error::Corrupt(Rot::KeptFormat(1))),
            )
        })
        .collect();
    want.push((blob, refusals));
    assert_eq!(want, got);
}

fn kept_sample(ctor: Option<CatCtorId>) -> KeptRow {
    KeptRow {
        relation: 339,
        group: "database".into(),
        ctor,
        fields: vec![
            KeptField::Int(7),
            KeptField::Instant(-3),
            KeptField::Text("page 9".into()),
        ],
    }
}

/// Returns a row of each constructor of the roots heap, and of each case within one.
fn samples() -> Vec<RootsRow> {
    let held = |kind| RootsRow::Held {
        dropped: 4,
        module: "app".into(),
        name: "c".into(),
        holder: "app-2".into(),
        kind,
    };
    let kept = |ctor| roots::kept(&kept_sample(ctor));
    let mark = |origin| Mark {
        role: -2,
        origin,
        text: "bundle".into(),
    };
    vec![
        RootsRow::HeapRoot {
            rel: Stored::<CatRelId>::new(11).id(),
            ctor: Stored::<CatCtorId>::new(12).id(),
            heap: u32::MAX,
            at: Pid::from_raw(13),
            large: (u32::MAX - 1, Pid::from_raw(31)),
        },
        RootsRow::IndexRoot {
            index: Stored::new(1 << 40).id(),
            at: Pid::from_raw(14),
        },
        RootsRow::OrderKey {
            ctor: 15,
            key: OrderKey::new(vec![0x80, 0x02]).expect("an order key"),
        },
        RootsRow::Migration {
            version: 16,
            text: "migration 16".into(),
        },
        RootsRow::HistoryHeap {
            rel: Stored::<CatRelId>::new(17).id(),
            ctor: Stored::<CatCtorId>::new(18).id(),
            heap: 19,
            at: Pid::from_raw(20),
            large: (32, Pid::from_raw(33)),
        },
        RootsRow::HistoryIndex {
            rel: Stored::<CatRelId>::new(21).id(),
            owner: 22,
            at: Pid::from_raw(23),
        },
        held(Kind::Constraint(Stored::<CatConstraintId>::new(24).id())),
        held(Kind::Check(Stored::<CatConstraintId>::new(25).id())),
        held(Kind::Unique(Stored::<CatIndexId>::new(26).id())),
        held(Kind::Key {
            index: Stored::<CatIndexId>::new(27).id(),
            relation: Stored::<CatRelId>::new(28).id(),
            fields: vec![
                Stored::<CatFieldId>::new(29).id(),
                Stored::<CatFieldId>::new(1 << 50).id(),
            ],
        }),
        RootsRow::Dormant {
            version: 30,
            role: "reader".into(),
        },
        RootsRow::Deployment(Fact::Deployed),
        RootsRow::Deployment(Fact::Family("app".into(), -31)),
        RootsRow::Deployment(Fact::Registered(32, mark(Origin::Open))),
        RootsRow::Deployment(Fact::Registered(33, mark(Origin::Command))),
        kept(None),
        kept(Some(Stored::<CatCtorId>::new(318).id())),
        RootsRow::Deployment(Fact::Expired(-34, 35)),
    ]
}

#[test]
fn a_row_of_every_roots_constructor_reads_back_through_the_roots_heap() {
    let rows = samples();
    let ids: BTreeSet<u32> = rows.iter().map(|r| r.parts().0).collect();
    assert_eq!((0..16).collect::<BTreeSet<u32>>(), ids);
    let mut keyed = BTreeSet::new();
    for row in &rows {
        if let Some(key) = row.key() {
            assert_eq!(row.parts().0, key.ctor(), "{key:?}");
            keyed.insert(key.ctor());
        }
    }
    assert_eq!(5, keyed.len());
    let mut read = Vec::new();
    let mut sim = Sim::new(5, Config::default());
    finished(&mut sim, |rt: SimRuntime| {
        let pager = Pager::create(rt.clone(), &options(64)).expect("create");
        let (catalog, txns) = Catalog::create(rt, &pager).expect("the catalog");
        let begun = txns.begin(&pager).expect("a transaction");
        for row in &rows {
            insert_row(
                &pager,
                &txns,
                catalog.roots.heap(),
                begun.xid(),
                &row.encode(),
            )
            .expect("the row is written");
        }
        txns.commit(&pager, begun).expect("the commit").done();
        let hold = txns
            .take(Scope::Heaps(BTreeSet::from([ROOTS])))
            .expect("a snapshot");
        read = (catalog
            .roots
            .rows(&pager, &txns, &hold)
            .expect("the roots rows"))
        .into_iter()
        .map(|SeenRow { row, .. }| row)
        .collect();
    });
    let missing: Vec<&RootsRow> = rows.iter().filter(|r| !read.contains(r)).collect();
    assert_eq!(Vec::<&RootsRow>::new(), missing);
}

/// Returns the version that named each heap of a catalog after one migration, then its refusal
/// of a heap named by a later transaction that applied no migration.
fn born_after(seed: u64) -> (BTreeSet<u64>, Option<Error>) {
    let mut out = None;
    let mut sim = Sim::new(seed, Config::default());
    finished(&mut sim, |rt: SimRuntime| {
        let pager = Pager::create(rt.clone(), &options(64)).expect("create");
        let (mut catalog, txns) = Catalog::create(rt, &pager).expect("the catalog");
        catalog
            .migrate(
                &pager,
                &txns,
                "module m\nadd module m\nadd type T = { id: I64 }\nadd relation ts : T key id\n",
            )
            .expect("the migration applies");
        let retained = catalog
            .retained(&mut Reading::default(), &pager, &txns)
            .expect("the history");
        let versions = retained.born.values().copied().collect();
        let begun = txns.begin(&pager).expect("a transaction");
        let stray = RootsRow::HeapRoot {
            rel: Stored::<CatRelId>::new(1 << 20).id(),
            ctor: Stored::<CatCtorId>::new(1 << 20).id(),
            heap: 4242,
            at: Pid::from_raw(7),
            large: (4243, Pid::from_raw(8)),
        };
        insert_row(
            &pager,
            &txns,
            catalog.roots.heap(),
            begun.xid(),
            &stray.encode(),
        )
        .expect("the row is written");
        txns.commit(&pager, begun).expect("the commit").done();
        out = Some((
            versions,
            catalog
                .retained(&mut Reading::default(), &pager, &txns)
                .err(),
        ));
    });
    out.expect("the case ran")
}

#[test]
fn a_heap_no_roots_row_names_is_damage_to_the_history() {
    let mut out = None;
    let mut sim = Sim::new(12, Config::default());
    finished(&mut sim, |rt: SimRuntime| {
        let pager = Pager::create(rt.clone(), &options(64)).expect("create");
        let (catalog, txns) = Catalog::create(rt, &pager).expect("the catalog");
        let roots = catalog.roots.heap();
        let mut versions = Vec::new();
        roots
            .scan(&pager, |v| versions.push(v))
            .expect("the roots scan");
        let (v, heap) = versions
            .into_iter()
            .find_map(|v| match RootsRow::decode(&v.row) {
                Ok(RootsRow::HeapRoot { heap, .. }) => Some((v, heap)),
                _ => None,
            })
            .expect("the create names a heap");
        let begun = txns.begin(&pager).expect("a transaction");
        roots
            .delete(
                &pager,
                crate::heap::WriteTarget::checked(v.tid, v.header),
                begun.xid(),
            )
            .kept(&Abandoning(()))
            .expect("the row is deleted")
            .unchecked(&Abandoning(()));
        txns.commit(&pager, begun).expect("the commit").done();
        out = Some((
            heap,
            catalog
                .retained(&mut Reading::default(), &pager, &txns)
                .err(),
        ));
    });
    let (heap, refused) = out.expect("the case ran");
    assert_eq!(Some(Error::Corrupt(Rot::Nameless(heap))), refused);
}

#[test]
fn every_heap_is_born_at_the_create_or_a_migration_and_one_named_by_neither_is_damage() {
    let (versions, refused) = born_after(11);
    assert_eq!(BTreeSet::from([0, 1]), versions);
    assert_eq!(Some(Error::Corrupt(Rot::Unborn(4242))), refused);
}

/// Returns a simulation over a catalog whose roots row of one heap names as its large-value store
/// the id `pick` takes of that heap's id, another heap's, that heap's store's and the roots
/// heap's store's, and that id.
fn naming_store(seed: u64, pick: usize) -> (Sim, u32) {
    let mut sim = Sim::new(seed, Config::default());
    let mut store = 0;
    finished(&mut sim, |rt: SimRuntime| {
        let pager = Pager::create(rt.clone(), &options(64)).expect("create");
        let (catalog, txns) = Catalog::create(rt, &pager).expect("the catalog");
        let roots = catalog.roots.heap();
        let mut named = Vec::new();
        roots
            .scan(&pager, |v| {
                if let Ok(row @ RootsRow::HeapRoot { .. }) = RootsRow::decode(&v.row) {
                    named.push((v, row));
                }
            })
            .expect("the roots scan");
        let [
            (
                v,
                RootsRow::HeapRoot {
                    rel,
                    ctor,
                    heap,
                    at,
                    large,
                },
            ),
            (
                _,
                RootsRow::HeapRoot {
                    heap: other,
                    large: (other_store, _),
                    ..
                },
            ),
            ..,
        ] = named.as_slice()
        else {
            panic!("the catalog names two heaps");
        };
        store = [*heap, *other, *other_store, LARGE][pick];
        let (rel, ctor, heap, at, large) = (*rel, *ctor, *heap, *at, (store, large.1));
        let shared = RootsRow::HeapRoot {
            rel,
            ctor,
            heap,
            at,
            large,
        };
        let begun = txns.begin(&pager).expect("a transaction");
        let target = crate::heap::WriteTarget::checked(v.tid, v.header);
        (roots
            .delete(&pager, target, begun.xid())
            .kept(&Abandoning(())))
        .expect("the row is deleted")
        .unchecked(&Abandoning(()));
        insert_row(&pager, &txns, roots, begun.xid(), &shared.encode()).expect("the row");
        txns.commit(&pager, begun).expect("the commit").done();
        pager.close();
    });
    (sim, store)
}

/// A catalog whose roots row of one heap names, as its large-value store, the id of that heap, of
/// another heap or store, or of the roots heap's store is damage the open refuses naming the id.
#[test]
fn a_store_sharing_its_id_with_another_heap_or_store_is_damage() {
    for pick in 0..4 {
        let (mut sim, store) = naming_store(20, pick);
        finished(&mut sim, |rt: SimRuntime| {
            let (pager, _) = Pager::open(rt.clone(), &options(64)).expect("reopen");
            let refused = Catalog::open(rt, &pager).err();
            assert_eq!(Some(Error::Corrupt(Rot::SharedStore(store))), refused);
            pager.close();
        });
    }
}

#[test]
fn a_roots_row_of_another_shape_is_refused_whole() {
    let arity = [4, 2, 2, 2, 4, 3, 5, 5, 5, 7, 2, 0, 2, 4, 5, 2, 0];
    let refused = |ctor: u32, fields: Vec<Value>| match ctor {
        6..=9 => Rot::PendingRow { ctor, fields },
        11..=13 | 15 => Rot::DeploymentRow { ctor, fields },
        14 => Rot::KeptRow(fields),
        _ => Rot::RootsCtor { ctor, fields },
    };
    let mut want = Vec::new();
    let mut got = Vec::new();
    for (ctor, n) in (0..).zip(arity) {
        let lengths = if n == 0 {
            vec![n + 1]
        } else {
            vec![n - 1, n + 1]
        };
        for len in lengths {
            let fields = vec![int(0); len];
            got.push(RootsRow::decode(&[sum(ctor, fields.clone())]));
            want.push(Err(refused(ctor, fields)));
        }
    }
    assert_eq!(want, got);
    assert_eq!(32, got.len());
}

#[test]
fn a_roots_row_that_is_not_one_sum_is_refused_whole() {
    let one = sum(11, Vec::new());
    for row in [
        Vec::new(),
        vec![int(1)],
        vec![one.clone(), one],
        vec![Value::Record(Vec::new())],
    ] {
        assert_eq!(Err(Rot::RootsRow(row.clone())), RootsRow::decode(&row));
    }
}

#[test]
fn a_roots_row_holding_a_text_for_an_id_is_refused_whole() {
    let row = sum(3, vec![text("1"), text("")]);
    assert_eq!(
        Err(Rot::NotAnId(text("1"))),
        RootsRow::decode(std::slice::from_ref(&row))
    );
}

#[test]
fn a_kept_row_holding_a_value_it_refuses_is_refused_whole() {
    let fields = |relation, format, bytes: Vec<u8>| {
        vec![
            int(relation),
            text("g"),
            int(318),
            int(format),
            Value::Bytes(bytes),
        ]
    };
    let cases = [
        (fields(339, 3, Vec::new()), Rot::KeptFormat(3)),
        (fields(339, 1, Vec::new()), Rot::KeptFormat(1)),
        (fields(-339, 2, Vec::new()), Rot::NegativeId(-339)),
        (
            fields(339, 2, vec![9]),
            Rot::KeptRow(fields(339, 2, vec![9])),
        ),
    ];
    let mut want = Vec::new();
    let mut got = Vec::new();
    for (stored, rot) in cases {
        let [
            Value::I64(relation),
            Value::Text(group),
            Value::I64(ctor),
            Value::I64(format),
            Value::Bytes(row),
        ] = stored.as_slice()
        else {
            panic!("a kept row's fields");
        };
        got.push(roots::kept_row(*relation, group, *ctor, *format, row));
        want.push(Err(rot));
    }
    assert_eq!(want, got);
}

#[test]
fn a_kept_row_reads_back_its_constructor_and_fields() {
    for ctor in [None, Some(Stored::<CatCtorId>::new(318).id())] {
        let RootsRow::Kept {
            relation,
            group,
            ctor: c,
            format,
            row,
        } = roots::kept(&kept_sample(ctor))
        else {
            panic!("a kept row");
        };
        assert_eq!(
            Ok(kept_sample(ctor)),
            roots::kept_row(relation, &group, c, format, &row)
        );
    }
}

#[test]
fn every_roots_row_encodes_as_the_file_format_holds_it() {
    let held =
        |tail: Vec<Value>| [vec![int(4), text("app"), text("c"), text("app-2")], tail].concat();
    let key: Vec<u8> = [29u64.to_le_bytes(), (1u64 << 50).to_le_bytes()].concat();
    let page = |ctor| {
        let mut fields = vec![0];
        fields.extend(7i64.to_le_bytes());
        fields.push(2);
        fields.extend((-3i64).to_le_bytes());
        fields.push(1);
        fields.extend(6u64.to_le_bytes());
        fields.extend(b"page 9");
        vec![
            int(339),
            text("database"),
            int(ctor),
            int(2),
            Value::Bytes(fields),
        ]
    };
    let want = vec![
        sum(
            0,
            vec![
                int(11),
                int(12),
                int(4_294_967_295),
                int(13),
                int(4_294_967_294),
                int(31),
            ],
        ),
        sum(1, vec![int(1 << 40), int(14)]),
        sum(2, vec![int(15), Value::Bytes(vec![0x80, 0x02])]),
        sum(3, vec![int(16), text("migration 16")]),
        sum(
            4,
            vec![int(17), int(18), int(19), int(20), int(32), int(33)],
        ),
        sum(5, vec![int(21), int(22), int(23)]),
        sum(6, held(vec![int(24)])),
        sum(7, held(vec![int(25)])),
        sum(8, held(vec![int(26)])),
        sum(9, held(vec![int(27), int(28), Value::Bytes(key)])),
        sum(10, vec![int(30), text("reader")]),
        sum(11, Vec::new()),
        sum(12, vec![text("app"), int(-31)]),
        sum(13, vec![int(32), int(-2), int(0), text("bundle")]),
        sum(13, vec![int(33), int(-2), int(1), text("bundle")]),
        sum(14, page(0)),
        sum(14, page(318)),
        sum(15, vec![int(-34), int(35)]),
    ];
    let got: Vec<Value> = samples().iter().flat_map(RootsRow::encode).collect();
    assert_eq!(want, got);
}

#[test]
fn a_catalog_opens_over_a_kept_row_whose_fields_do_not_decode() {
    let blob = sum(
        14,
        vec![int(339), text("g"), int(0), int(2), Value::Bytes(vec![9])],
    );
    let mut status = None;
    let mut sim = Sim::new(21, Config::default());
    finished(&mut sim, |rt: SimRuntime| {
        let pager = Pager::create(rt.clone(), &options(64)).expect("create");
        let (catalog, txns) = Catalog::create(rt, &pager).expect("the catalog");
        status = txns.commit_log().status_pages().values().next().copied();
        let begun = txns.begin(&pager).expect("a transaction");
        insert_row(
            &pager,
            &txns,
            catalog.roots.heap(),
            begun.xid(),
            std::slice::from_ref(&blob),
        )
        .expect("the row is written");
        txns.commit(&pager, begun).expect("the commit").done();
        pager.flush_log();
    });
    let status = status.expect("a status page");
    let files = sim.files();
    let mut got = Vec::new();
    for damaged in [false, true] {
        let mut sim = Sim::with_files(22, Config::default(), files.clone());
        finished(&mut sim, |rt: SimRuntime| {
            let (pager, _) = Pager::open(rt.clone(), &options(64)).expect("reopen");
            if damaged {
                pager.plant_damage(status, Damage::Checksum);
            }
            let opened = Catalog::open(rt, &pager);
            let kept = opened.as_ref().map(|(catalog, txns, _)| {
                (!damaged)
                    .then(|| catalog.kept(&mut Reading::default(), &pager, txns).err())
                    .flatten()
            });
            got.push((
                damaged,
                pager.whole_cause().is_some(),
                kept.map_err(Clone::clone),
            ));
        });
    }
    let refused = Some(Error::Corrupt(Rot::KeptRow(vec![
        int(339),
        text("g"),
        int(0),
        int(2),
        Value::Bytes(vec![9]),
    ])));
    assert_eq!(
        vec![(false, false, Ok(refused)), (true, true, Ok(None))],
        got
    );
}
