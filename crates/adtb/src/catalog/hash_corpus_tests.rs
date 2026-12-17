//! The version hash of every migration of a corpus that logs each operator, each clause and each
//! constructor of their nested operands.

use std::collections::BTreeSet;

use adtb_lang::evolve::Source;
use adtb_lang::schema::{Schema, ValueDef};
use adtb_lang::types::Ty;

use crate::heap::FieldType;
use crate::key::Value;

use super::{layout, oplog};

const SAMPLE_LOG: [&str; 5] = [
    include_str!("hash_corpus/0001.adt"),
    include_str!("hash_corpus/0002.adt"),
    include_str!("hash_corpus/0003.adt"),
    include_str!("hash_corpus/0004.adt"),
    include_str!("hash_corpus/0005.adt"),
];

const BASE: &str = "module law
add module law
add type U = { id: Key us, label: Text }
add relation us : U key id generate sequence
add type P = A | B
add type Q = Q1 | Q2
add type K = A | B
add type Inner = A { x: Text, z: Text, q: Q } | B { x: Text, z: Text, q: Q }
add type T { id: Key ts, n: Text, h: Key us }
  = A { x: Text, z: Text, q: Q }
  | B { x: Text, z: Text, q: Q }
  | C { z: Text, y: Text }
add relation ts : T key id generate sequence
add set S of ts = A | B
add unique (x) in ts.A
add default ts.A.x = \"a\"
add type Badge = { id: I64, name: Text }
add relation badges : Badge key id
add type Holder = { id: Key holders, badge: Key badges }
add relation holders : Holder key id generate sequence
define fn f (t: T) -> Text = match t
  | A a -> a.x
  | B b -> b.x
  | C c -> c.z
define fn spare () -> I64 = 1
";

/// One migration of module `law` after `BASE` for each operator, in log order.
const OPERATORS: &[&str] = &[
    "module m2\nadd module m2",
    "module m2\ndrop module m2",
    "module law\ninstall geo \"1.2\" from \"geo-1.2.adtx\"",
    "module law\nuninstall geo",
    "module law\nadd type W = W1 | W2\nrename type W to W3\ndrop type W3",
    "module law
add type V = { id: Key vs, w: Text }
add relation vs : V key id generate sequence
rename relation vs to vs2
drop relation vs2
drop type V",
    "module law\nadd set R of ts = A | B | C\nrename set R of ts to R2\ndrop set R2 of ts",
    "module law
add constructor P.F
add constructor P.G before A
add constructor P.H after B
rename constructor P.H to H2
enable P.H2
deprecate P.H2",
    "module law\nremove constructor P.H2",
    "module law\ndeprecate ts.C\nenable ts.C\nenable P.G\ndisable P.G\nenable P.F\ndeprecate P.F",
    "module law
add constraint blankish =
  from t in ts
  where match t
    | A a -> scalar_len(a.x) == 0
    | B b -> scalar_len(b.x) == 0
    | C c -> scalar_len(c.z) == 0
  select t
add computed ts.label: Text = match self
  | A a -> a.x
  | B b -> b.x
  | C c -> c.z
add constructor T.E { w: Text }
  arm f: E e -> e.w
  arm blankish: E e -> scalar_len(e.w) == 0
  arm ts.label: E e -> e.w
drop constraint blankish
drop computed ts.label",
    "module law
drop default ts.A.x
split constructor T.A into A1 { x: Text, z: Text } | A2 { x: Text, z: Text }
  by match
    | A { q: Q1, x, z } -> A1 { x: x, z: z }
    | A { q: Q2, x, z } -> A2 { x: x, z: z }
  unique (z) in A1
  index (z) in A2
  interval index (span(x, z)) in A2
  arm f: A1 a -> a.x
  arm f: A2 a -> a.x",
    "module law
add type K2 = A1 | A2
drop unique (z) in ts.A1
drop index (z) in ts.A2
drop interval index (span(x, z)) in ts.A2
merge constructor T.(A1 | A2) into A { k: K2, x: Text, z: Text }
  arm f: A a -> a.x",
    "module law
drop unique (x) in ts.A
merge constructor T.(A | B) into M { k: K, x: Text, z: Text }
  by match
    | A a -> M { k: A, x: a.x, z: a.z }
    | B b -> M { k: B, x: b.x, z: b.z }
  arm f: M m -> m.x",
    "module law
add type Inner2 = C { z: Text, y: Text } | E { w: Text }
nest constructor T.(C | E) into N { inner: Inner2 }
  arm f: N n -> match n.inner | C c -> c.z | E e -> e.w",
    "module law\nunnest constructor T.N\n  arm f: C c -> c.z\n  arm f: E e -> e.w",
    "module law
add field T.C.w: Text fill \"w\"
add field T.m: Text fill \"m\"
alter field T.h on delete cascade
rename field T.C.w to w2
drop field T.C.w2",
    "module law\nmove field T.C.y to T fill match\n  | M m -> \"\"\n  | E e -> \"\"",
    "module law\nmove field T.y to T.C",
    "module law
add unique (z) in ts.C
drop unique (z) in ts.C
add index (n) in ts.(C | E)
add interval index (span(label, label)) in us
drop index (n) in ts.(C | E)
rekey relation badges key name\n  carry Holder.badge",
    "module law
add default ts.C.z = \"c\"
drop default ts.C.z
define fn g (x: Text) -> Text = x
redefine fn g (x: Text) -> Text = x ++ \"!\"
drop fn g",
    "module law
define aggregate shortest (x: Text) -> Text =
  state { best: Text }
  init { best: \"\" }
  step (s, x) -> if scalar_len(x) < scalar_len(s.best) then { best: x } else s
  merge (a, b) -> if scalar_len(b.best) < scalar_len(a.best) then b else a
  finish s -> s.best
drop aggregate shortest",
    "module law
add constraint blank = from t in ts where t.n == \"\" select t
drop constraint blank
add check named on ts (scalar_len(n) > 0)
drop check named",
    "module law
define fn labels () -> Set ({ label: Text }) = from u in us select { label: u.label }
store labels
  key label",
    "module law\nunstore labels",
    "module law
add computed ts.width: I64 = scalar_len(self.n)
redefine computed ts.width: I64 = 2 * scalar_len(self.n)
drop computed ts.width",
    "module law
grant read us, call fn f to support
grant update ts.(M | E) (M.x, n) to support with grant option
revoke read us from support",
    "module law\nadopt tzdb \"2026b\" from \"tz-2026b.tzif\"",
    "module law\nscript\n  insert us { label: \"one\" }",
    "module law\ndrop field T.m",
    "module law\nrevert 0036\n  fill T.m = \"m\"",
    "module law\nadd set Named of us = U\nadd unique (label) in us.Named",
];

/// The hex of the version hash after each migration of `SAMPLE_LOG`, then of `BASE` and
/// `OPERATORS`.
const HASHES: &[&str] = &[
    "6af8f6ca2f9fc6311a43a54430ffd4e0fddbdc5865fb9c675a5fb8f26c16cb13",
    "bdd3c681d76add8bd28d5983d053541b37f01dab7f0d5c47682224e181075022",
    "fef00e57ca0885591673d1db82c1faf3156d1d4289aa3f108923174896ba1614",
    "e0720bd746f44d33ad0b794f5971bc42ebffaae9debbeb16fc8ff7894b40a881",
    "ac162caae807584717e8152bcce2c1110ee3437f35ad1f44386432734bcdeff9",
    "b7fa2889e3408ecb8d013023410e7e3ff4195a1c5e58b6441e238f34413fb9da",
    "4dc7ebba8f0c550f019d8a0c433038ede2aa6142ec34e26d3333dc6770e7254b",
    "44cceebeabeab8ce8ca7d9c86e0fa6252a037156e7e65b51e56b32ac1763e6db",
    "3dc68ec01da38acadba5f74cb6e08e8bde9f936d1743da6abbd368375548079b",
    "548db62e92326187fd7f9821837ff19eca5e97c035d7485277dd38c41b1d6891",
    "1d6202b89a6e215648f44a87f643831373cca2f82fcd2f6e48e1f5792f43c50c",
    "a5fdabf6024413867d625e1be0f567b0b7c09c7dcfca42540e268377e146ecac",
    "a43373b9b0b94768f6fe05cb5124ccd54a7f0c9ebf26d7ca44a9e357f2c0bbf6",
    "16c6b5ffb1828520061bcc89f5635b01a775619e60ac1c0110fff024f2c973f5",
    "e742006c0a8c04aba6bdaef99bb674311d2449ca6a9fd6b912dc86a6c2f42c9c",
    "645fb5e264f73c175a00c399f3504e85e4736d2d7a278a69e6b40df69a09f638",
    "9b44b5524e202e933bdfc4b3770f66b070ab88cc6dcb195250f9b7b6f4d52aa0",
    "a94878242911a7d8c58c7be31cee6a106e3bfeb58bbd21279cdc212f2c176990",
    "50b4596e785164045931236d4d937bb22565d2f6c71d255bd638a8920d7ab209",
    "297092672e09bc108b1d60931a4307522fd8822c492a4ca60349939f720901c6",
    "1cf053cb6ad71e18af59b6b6c6e284bd0ac9e01116ca2b2fe705d98f3ad003b4",
    "7f570d83fae36c44d9cdbf09166df0a971985529545458b5aec3700f9bd21419",
    "1e02a84d642beb2adbdd3c497a47de9740ddcc7b5a1d0b09bbc9898c9d904259",
    "c85f651d1b4d69443708212342eea55c1d58efe40df8295ad9c2b6d6b37a27dd",
    "a6ccda0c69c33bf85705015ee51841f438df330fd591abed671e91b3f5b5dc15",
    "5d1b50d4190c22ea641bd5199f5fc5052d5fc74934e389171fcef9569dda1525",
    "ecd29c6f4d955c2a6867b93d4412bd478c4f99c9e15613f17b68f9105c2fea6e",
    "5bd3fb3ef72cce1e710d1d594d835b39b2977134540a71a2c80f7ec58375a06b",
    "a99780b7e602a014f27d22167538c449b3cf4fe4a381c7f9c203a9c62540b51f",
    "3ec9d8b94fcb23bb41e96d58e31ef4d73a31cd16762f705dc417289bbf8fa93f",
    "50411253181f546e2fc1f63940a3e99ebb966d0e32447121a16d34d7c3c2725e",
    "a8a505ca7c9c8cec188d2c166281ae6ad504c0ec33d5d4b577051c865672ba93",
    "68aca4936b9bfd88a29b246fafb85cb1845f91a93987a420bab9cda32f8ab27c",
    "50a52271a52c412156d6e2a859b448975a40f1c0c415a65ff8f627ad43e8a5d8",
    "62339ad1262fb4297a8c2926c747c95338f19145d1cf6365da6744d592e6d2ee",
    "75f11ace646904be7d9a557aed558318bee48a357702f6748159b92bfa995364",
    "a64fd639c95b7038a9f49a079ea190ece71438eecd17e583348f99a9162a1d27",
    "4f4fde0ba8bc7af30bea4a0198f61de814fa4d6834a500999c96280587c34d27",
];

fn migrated(from: &Source, text: &str) -> Source {
    let file = adtb_lang::parse::parse_migration(text, adtb_lang::parse::Options::default())
        .ok()
        .unwrap_or_else(|_| panic!("the migration parses: {text}"));
    from.migrate(&file, text).unwrap_or_else(|f| match f {
        adtb_lang::evolve::Failed::Refused(r) => panic!(
            "the migration applies: {text}\n{:?}\n{:?}",
            r.operators, r.recheck
        ),
        adtb_lang::evolve::Failed::Broken(d) => panic!("the migration applies: {text}\n{d:?}"),
    })
}

fn hex(h: [u8; 32]) -> String {
    h.iter().map(|b| format!("{b:02x}")).collect()
}

/// Returns the type of field `field` of the rows of `catalog::{relation}`.
fn field_ty(schema: &Schema, relation: &str, field: &str) -> Ty {
    let m = schema.module_named("catalog").expect("the catalog module");
    let Some(&ValueDef::Relation(r)) = schema.module(m).values.get(relation) else {
        panic!("the catalog declares relation `{relation}`")
    };
    layout::row(schema, r, 0)
        .into_iter()
        .find(|(n, _)| n == field)
        .unwrap_or_else(|| panic!("a row of `{relation}` has field `{field}`"))
        .1
}

/// Add the type and constructor names of each sum value `v` of type `ty` holds, itself included.
fn reach(schema: &Schema, ty: &Ty, v: &Value, out: &mut BTreeSet<(String, String)>) {
    let Value::Sum { ctor, fields } = v else {
        return;
    };
    let Ty::Data { def, .. } = ty else {
        panic!("{ty:?} holding {v:?} is a declared sum")
    };
    let declared = schema.ty(*def);
    out.insert((
        declared.name.clone(),
        declared.ctors()[*ctor as usize].name.clone(),
    ));
    let types = layout::ctors(schema, ty).swap_remove(*ctor as usize).1;
    for ((_, t), v) in types.iter().zip(fields) {
        reach(schema, t, v, out);
    }
}

/// Add the type and constructor names of every constructor of `ty`, when it is a sum, and of
/// every sum a field of one of them holds, at any depth.
fn every_ctor(schema: &Schema, ty: &Ty, out: &mut BTreeSet<(String, String)>) {
    let (FieldType::Sum(_), Ty::Data { def, .. }) = (layout::field_type(schema, ty), ty) else {
        return;
    };
    let declared = schema.ty(*def);
    for (c, (_, fields)) in declared.ctors().iter().zip(layout::ctors(schema, ty)) {
        if out.insert((declared.name.clone(), c.name.clone())) {
            for (_, t) in &fields {
                every_ctor(schema, t, out);
            }
        }
    }
}

#[test]
fn every_version_of_a_log_holding_each_operator_keeps_its_stored_hash() {
    let mut src = Source::default();
    src.packages.insert(
        "geo-1.2.adtx".into(),
        "type Cell = { lat: F64, lon: F64 }\nfn scale (x: F64) -> F64 = x * 2.0".into(),
    );
    src.packages.insert("tz-2026b.tzif".into(), "zones".into());
    for text in SAMPLE_LOG.iter().chain([&BASE]).chain(OPERATORS) {
        src = migrated(&src, text);
    }
    let schema = src.schema().expect("it builds");
    let (op_ty, clause_ty) = (
        field_ty(&schema, "migration_ops", "op"),
        field_ty(&schema, "migration_clauses", "body"),
    );
    let (mut got, mut reached) = (Vec::new(), BTreeSet::new());
    oplog::chain(&schema, &src, |_, ops, h| {
        for row in ops {
            reach(&schema, &op_ty, row.op(), &mut reached);
            for c in row.clauses() {
                reach(&schema, &clause_ty, c, &mut reached);
            }
        }
        got.push(hex(h));
    })
    .expect("every logged migration resolves");
    let mut want = BTreeSet::new();
    every_ctor(&schema, &op_ty, &mut want);
    every_ctor(&schema, &clause_ty, &mut want);
    for never in ["PrimaryKey", "Implied"] {
        assert!(want.remove(&("IndexKind".to_owned(), never.to_owned())));
    }
    let missed: Vec<_> = want.difference(&reached).collect();
    assert!(missed.is_empty(), "the corpus logs no {missed:?}");
    assert_eq!(HASHES, got);
}

#[test]
fn a_scope_naming_a_set_hashes_otherwise_than_one_listing_its_constructors() {
    let base = migrated(
        &migrated(&Source::default(), BASE),
        "module law\nadd set Only of ts = A",
    );
    let hash = |scope: &str| {
        let src = migrated(&base, &format!("module law\nadd unique (z) in ts.{scope}"));
        oplog::version_hash(&src).expect("the log resolves")
    };
    assert_ne!(hash("Only"), hash("(A)"));
}
