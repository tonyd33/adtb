use std::collections::{BTreeMap, BTreeSet};

use super::*;
use crate::kernel::Bounds;
use crate::schema::Committed;

fn int() -> Ty {
    Ty::Base(Base::I64)
}

fn free(terms: &Terms, t: Tm) -> BTreeSet<Var> {
    Frees::default().of(terms, t).iter().copied().collect()
}

#[test]
fn a_binder_binds_its_variable_only_in_the_children_it_scopes() {
    let mut terms = Terms::default();
    let x = terms.var("x", int());
    let read = terms.add(Kind::Var(x), int());
    let xs = terms.var("xs", set(int()));
    let read_xs = terms.add(Kind::Var(xs), set(int()));
    let fn_ty = Ty::Fn(Box::new(int()), Box::new(int()));
    let cases = [
        (
            "a let read in its own value",
            Kind::Let(x, read, read),
            int(),
            vec![x],
        ),
        (
            "a for read in its own source",
            Kind::For(xs, read_xs, read_xs),
            set(int()),
            vec![xs],
        ),
        ("a lambda", Kind::Lam(x, read), fn_ty, Vec::new()),
        ("a fix", Kind::Fix(vec![(x, read)], read), int(), Vec::new()),
    ];
    for (what, kind, ty, want) in cases {
        let t = terms.add(kind, ty);
        assert_eq!(BTreeSet::from_iter(want), free(&terms, t), "{what}");
    }
}

#[test]
fn renaming_copies_a_term_whose_binder_is_free_in_its_own_value() {
    let mut terms = Terms::default();
    let x = terms.var("x", int());
    let y = terms.var("y", int());
    let read = terms.add(Kind::Var(x), int());
    let test = terms.add(Kind::Const(Const::Int(1)), int());
    let inner = terms.add(Kind::Let(x, read, read), int());
    let t = terms.add(Kind::If(test, inner, inner), int());
    let c = terms.renamed(t, &BTreeMap::from([(x, y)]), &mut Frees::default());
    assert_ne!(c, t);
    assert_eq!(free(&terms, c), BTreeSet::from([y]));
}

struct Fixture {
    schema: Committed,
    ts: RelId,
    us: RelId,
    t: TypeId,
    f: FnId,
}

impl Fixture {
    fn new() -> Fixture {
        let src = "module m
type T { id: Key ts } = A { x: I64 } | B { x: I64 } | C
relation ts : T key id generate sequence
type U = { id: Key us }
relation us : U key id generate sequence
fn f (n: I64) -> I64 = n";
        let parsed = crate::parse::parse_schema(src, crate::parse::Options::default());
        let file = parsed.ok().expect("the schema parses");
        let schema = crate::schema::build(&[(crate::span::FileId::FIRST, file)])
            .unwrap_or_else(|_| panic!("the schema builds"));
        let rel = |name: &str| {
            RelId(
                schema
                    .relations
                    .iter()
                    .position(|r| r.name == name)
                    .expect("a relation of that name") as u32,
            )
        };
        let (ts, us) = (rel("ts"), rel("us"));
        let t = schema.relation(ts).elem_def;
        let m = schema.module(schema.module_named("m").expect("module m"));
        let Some(&crate::schema::ValueDef::Function(f)) = m.values.get("f") else {
            panic!("no function `f`");
        };
        Fixture {
            schema,
            ts,
            us,
            t,
            f,
        }
    }

    fn row(&self, ctors: Option<CtorSet>) -> Ty {
        Ty::Data {
            def: self.t,
            args: Vec::new(),
            ctors,
        }
    }

    fn option(&self, t: Ty) -> Ty {
        super::Build::data(self.schema.prelude().option(), vec![t])
    }

    fn bool(&self) -> Ty {
        super::Build::data(self.schema.prelude().bool(), Vec::new())
    }
}

fn text() -> Ty {
    Ty::Base(Base::Text)
}

fn set(t: Ty) -> Ty {
    Ty::Set(Box::new(t))
}

fn one(terms: &mut Terms) -> Tm {
    terms.add(Kind::Const(Const::Int(1)), int())
}

fn word(terms: &mut Terms) -> Tm {
    terms.add(Kind::Const(Const::Text("w".into())), text())
}

/// Returns the node `kind` at `ty` as a root without parameters and as the node that breaks an
/// invariant.
fn alone(terms: &mut Terms, kind: Kind, ty: Ty) -> (Tm, Vec<Var>, Tm) {
    let t = terms.add(kind, ty);
    (t, Vec::new(), t)
}

/// Returns a hand-built root, its parameters and the node that breaks an invariant.
type Build = fn(&Fixture, &mut Terms) -> (Tm, Vec<Var>, Tm);

/// Returns the refusals of binding, constructor sets, branches and functions.
fn binding_refusals() -> Vec<(&'static str, Build)> {
    vec![
        ("`x` is read where nothing binds it", |_, terms| {
            let x = terms.var("x", int());
            let read = terms.add(Kind::Var(x), int());
            (read, Vec::new(), read)
        }),
        ("the node is `Text`, not `I64`", |_, terms| {
            let x = terms.var("x", int());
            let read = terms.add(Kind::Var(x), text());
            (read, vec![x], read)
        }),
        (
            "constructor set [1, 0] is not sorted and distinct",
            |fx, terms| {
                let s = Some(vec![1, 0]);
                let r = terms.add(Kind::Rel(fx.ts, s.clone()), set(fx.row(s)));
                (r, Vec::new(), r)
            },
        ),
        (
            "constructor set [0, 5] names a constructor past 3",
            |fx, terms| {
                let s = Some(vec![0, 5]);
                let r = terms.add(Kind::Rel(fx.ts, s.clone()), set(fx.row(s)));
                (r, Vec::new(), r)
            },
        ),
        ("the node is `Set I64`, not `Set T`", |fx, terms| {
            let r = terms.add(Kind::Rel(fx.ts, None), set(int()));
            (r, Vec::new(), r)
        }),
        ("the condition is not `Bool`", |_, terms| {
            let c = one(terms);
            alone(terms, Kind::If(c, c, c), int())
        }),
        (
            "the then branch is `Text`, not a subtype of `I64`",
            |fx, terms| {
                let b = terms.var("b", fx.bool());
                let test = terms.add(Kind::Var(b), fx.bool());
                let (w, c) = (word(terms), one(terms));
                let t = terms.add(Kind::If(test, w, c), int());
                (t, vec![b], t)
            },
        ),
        (
            "the bound value is `Text`, not a subtype of `I64`",
            |_, terms| {
                let x = terms.var("x", int());
                let w = word(terms);
                let read = terms.add(Kind::Var(x), int());
                alone(terms, Kind::Let(x, w, read), int())
            },
        ),
        (
            "the lambda is `I64 -> I64`, not a subtype of `Text -> I64`",
            |_, terms| {
                let x = terms.var("x", int());
                let read = terms.add(Kind::Var(x), int());
                let ty = Ty::Fn(Box::new(text()), Box::new(int()));
                alone(terms, Kind::Lam(x, read), ty)
            },
        ),
        ("the applied term is `I64`, not a function", |_, terms| {
            let c = one(terms);
            alone(terms, Kind::App(c, c), int())
        }),
        ("`f` takes 1 arguments, given 0", |fx, terms| {
            let call = Kind::Call {
                func: fx.f,
                type_args: Vec::new(),
                args: Vec::new(),
                site: Site(Span::default()),
            };
            alone(terms, call, int())
        }),
    ]
}

/// Returns an arm of each of `ctors`, its variable of the type `ty` gives, making `body`.
fn arms(terms: &mut Terms, ctors: [u32; 3], body: Tm, ty: impl Fn(u32) -> Ty) -> Vec<CaseArm<Tm>> {
    let arm = |ctor| CaseArm {
        ctor,
        var: terms.var("a", ty(ctor)),
        body,
    };
    ctors.into_iter().map(arm).collect()
}

/// Returns the refusals of records, fields, constructors and cases.
fn data_refusals() -> Vec<(&'static str, Build)> {
    vec![
        ("the record's fields are not sorted by name", |_, terms| {
            let c = one(terms);
            let ty = Ty::Record(Fields::new([("a".into(), int()), ("b".into(), int())]));
            alone(
                terms,
                Kind::Record(vec![("b".into(), c), ("a".into(), c)]),
                ty,
            )
        }),
        ("a record is not typed by a record", |_, terms| {
            alone(terms, Kind::Record(Vec::new()), int())
        }),
        ("the record's labels are not its type's", |_, terms| {
            let c = one(terms);
            let ty = Ty::Record(Fields::new([("b".into(), int())]));
            alone(terms, Kind::Record(vec![("a".into(), c)]), ty)
        }),
        (
            "`T` has no field `x` every constructor holds",
            |fx, terms| {
                let r = terms.var("r", fx.row(None));
                let read = terms.add(Kind::Var(r), fx.row(None));
                let t = terms.add(Kind::Field(read, "x".into()), int());
                (t, vec![r], t)
            },
        ),
        (
            "constructor 2 is not one of the node's type",
            |fx, terms| {
                let ctor = Kind::Ctor {
                    ctor: 2,
                    fields: Vec::new(),
                };
                alone(terms, ctor, fx.row(Some(vec![0, 1])))
            },
        ),
        (
            "the constructor's fields are not its declaration's",
            |fx, terms| {
                let ctor = Kind::Ctor {
                    ctor: 0,
                    fields: Vec::new(),
                };
                alone(terms, ctor, fx.row(None))
            },
        ),
        ("a constructor is not typed by a sum", |_, terms| {
            let ctor = Kind::Ctor {
                ctor: 0,
                fields: Vec::new(),
            };
            alone(terms, ctor, int())
        }),
        (
            "the arms are [1, 0, 2], the scrutinee's constructors [0, 1, 2]",
            |fx, terms| {
                let r = terms.var("r", fx.row(None));
                let read = terms.add(Kind::Var(r), fx.row(None));
                let c = one(terms);
                let arms = arms(terms, [1, 0, 2], c, |k| fx.row(Some(vec![k])));
                let t = terms.add(
                    Kind::Case {
                        scrutinee: read,
                        arms,
                    },
                    int(),
                );
                (t, vec![r], t)
            },
        ),
        ("an arm's variable is `T`, not `T.A`", |fx, terms| {
            let r = terms.var("r", fx.row(None));
            let read = terms.add(Kind::Var(r), fx.row(None));
            let c = one(terms);
            let arms = arms(terms, [0, 1, 2], c, |_| fx.row(None));
            let t = terms.add(
                Kind::Case {
                    scrutinee: read,
                    arms,
                },
                int(),
            );
            (t, vec![r], t)
        }),
        ("the scrutinee is not a sum", |_, terms| {
            let c = one(terms);
            let scrutinee = Kind::Case {
                scrutinee: c,
                arms: Vec::new(),
            };
            alone(terms, scrutinee, int())
        }),
    ]
}

/// Returns the refusals of constants, primitives, sets and aggregates.
fn value_refusals() -> Vec<(&'static str, Build)> {
    vec![
        ("the constant is typed `I64`", |_, terms| {
            alone(terms, Kind::Const(Const::Text("w".into())), int())
        }),
        ("the constant is typed `I64`", |_, terms| {
            let child = terms.add(Kind::Const(Const::Text("w".into())), int());
            let parent = terms.add(Kind::Singleton(child), set(int()));
            (parent, Vec::new(), child)
        }),
        ("`Add` takes 2 arguments, given 1", |_, terms| {
            let c = one(terms);
            alone(terms, Kind::Prim(Prim::Add, vec![c]), int())
        }),
        ("`Eq` is `Bool`, not a subtype of `I64`", |_, terms| {
            let c = one(terms);
            alone(terms, Kind::Prim(Prim::Eq, vec![c, c]), int())
        }),
        ("a set term is not a set", |_, terms| {
            alone(terms, Kind::EmptySet, int())
        }),
        (
            "the element is `Text`, not a subtype of `I64`",
            |_, terms| {
                let w = word(terms);
                alone(terms, Kind::Singleton(w), set(int()))
            },
        ),
        ("a union of a term that is not a set", |_, terms| {
            let c = one(terms);
            alone(terms, Kind::Union(c, c), set(int()))
        }),
        ("a generator over a term that is not a set", |_, terms| {
            let x = terms.var("x", int());
            let c = one(terms);
            alone(terms, Kind::For(x, c, c), set(int()))
        }),
        ("a test of a term that is not a set", |fx, terms| {
            let c = one(terms);
            alone(terms, Kind::IsEmpty(c), fx.bool())
        }),
        (
            "the kind's type is `Bool`, not a subtype of `I64`",
            |_, terms| {
                let e = terms.add(Kind::EmptySet, set(int()));
                alone(terms, Kind::Exists(e), int())
            },
        ),
        ("an aggregate over a term that is not a set", |_, terms| {
            let x = terms.var("x", int());
            let c = one(terms);
            let agg = Kind::Agg {
                op: Agg::Count,
                nonempty: false,
                var: x,
                source: c,
                body: c,
            };
            alone(terms, agg, int())
        }),
    ]
}

/// Returns the refusals of term formers over an operand of another type than they take.
fn former_refusals() -> Vec<(&'static str, Build)> {
    vec![
        ("the count is `Text`, not `I64`", |_, terms| {
            let x = terms.var("x", int());
            let w = word(terms);
            let e = terms.add(Kind::EmptySet, set(int()));
            let top = Kind::Top {
                count: w,
                keys: Vec::new(),
                var: x,
                source: e,
            };
            alone(terms, top, set(int()))
        }),
        ("the point is `I64`", |_, terms| {
            let c = one(terms);
            let at = Kind::At {
                instant: true,
                point: c,
                pins: None,
                body: c,
            };
            alone(terms, at, int())
        }),
        ("the restricted term is `I64`, not a set", |fx, terms| {
            let c = one(terms);
            alone(
                terms,
                Kind::Restrict(c, vec![0]),
                set(fx.row(Some(vec![0]))),
            )
        }),
        (
            "the dereferenced term is `I64`, not a key of a declared relation",
            |fx, terms| {
                let c = one(terms);
                let deref = Kind::Deref {
                    key: c,
                    reference: false,
                    admits: None,
                };
                alone(terms, deref, fx.row(None))
            },
        ),
        ("`key` of a term that is not a row", |fx, terms| {
            let c = one(terms);
            let ty = Ty::Key {
                rel: RelRef::Declared(fx.ts),
                ctors: KeyCtors::All,
            };
            alone(terms, Kind::Key(c), ty)
        }),
        (
            "the tagged term is `I64`, not of a declared sum",
            |fx, terms| {
                let c = one(terms);
                alone(terms, Kind::Tag(c), Ty::Tag(Box::new(fx.row(None))))
            },
        ),
        (
            "the kind's type is `Result I64 Fault`, not a subtype of `I64`",
            |_, terms| {
                let c = one(terms);
                alone(terms, Kind::Try(c), int())
            },
        ),
        (
            "the kind's type is `a write`, not a subtype of `I64`",
            |_, terms| alone(terms, Kind::Skip, int()),
        ),
        ("the failure's text is `I64`, not `Text`", |_, terms| {
            let c = one(terms);
            alone(terms, Kind::Fail(c), Ty::Change)
        }),
    ]
}

/// Returns the refusals of an own key narrowed off a value that is no row, of another field
/// narrowed, and of a dereference typed narrower than what it admits.
fn key_refusals() -> Vec<(&'static str, Build)> {
    vec![
        (
            "the own key `id` of a value that is no row of the snapshot is narrowed",
            |fx, terms| {
                let n = one(terms);
                let id = terms.add(Kind::KeyOf(fx.ts, n), key(fx.ts, None));
                let fields = vec![("id".into(), id), ("x".into(), n)];
                let built = terms.add(Kind::Ctor { ctor: 0, fields }, fx.row(Some(vec![0])));
                let (r, read) = row_var(fx, terms, Some(vec![0]));
                let own = Kind::Field(read, "id".into());
                let own = terms.add(own, key(fx.ts, Some(vec![0])));
                let t = terms.add(Kind::Let(r, built, own), key(fx.ts, None));
                (t, vec![], own)
            },
        ),
        (
            "field `k` is `Key ts.A`, narrower than declared",
            |fx, terms| {
                let ty = Ty::Record(Fields::new([("k".into(), key(fx.ts, None))]));
                let r = terms.var("r", ty.clone());
                let read = terms.add(Kind::Var(r), ty);
                let narrowed = Kind::Field(read, "k".into());
                let t = terms.add(narrowed, key(fx.ts, Some(vec![0])));
                (t, vec![r], t)
            },
        ),
        (
            "the kind's type is `T.(A | B)`, not a subtype of `T.A`",
            |fx, terms| {
                let k = terms.var("k", key(fx.ts, None));
                let read = terms.add(Kind::Var(k), key(fx.ts, None));
                let deref = Kind::Deref {
                    key: read,
                    reference: false,
                    admits: Some(vec![0, 1]),
                };
                let t = terms.add(deref, fx.row(Some(vec![0])));
                (t, vec![k], t)
            },
        ),
    ]
}

fn key(rel: RelId, ctors: Option<CtorSet>) -> Ty {
    Ty::Key {
        rel: RelRef::Declared(rel),
        ctors: KeyCtors::of_row(ctors),
    }
}

/// Returns a variable of `T` at `ctors` and a read of it.
fn row_var(fx: &Fixture, terms: &mut Terms, ctors: Option<CtorSet>) -> (Var, Tm) {
    let r = terms.var("r", fx.row(ctors.clone()));
    let read = terms.add(Kind::Var(r), fx.row(ctors));
    (r, read)
}

/// Returns the refusals of generated values and placeholders.
fn generator_refusals() -> Vec<(&'static str, Build)> {
    vec![
        (
            "the kind's type is `Instant`, not a subtype of `I64`",
            |fx, terms| alone(terms, Kind::Fresh(Generator::Clock, fx.ts), int()),
        ),
        (
            "the kind's type is `Key ts`, not a subtype of `Key us`",
            |fx, terms| {
                let fresh = Kind::Fresh(Generator::Sequence, fx.ts);
                alone(terms, fresh, key(fx.us, None))
            },
        ),
        (
            "the kind's type is `Instant`, not a subtype of `I64`",
            |fx, terms| {
                let placeholder = Kind::Placeholder {
                    occurrence: 0,
                    generator: Generator::Clock,
                    rel: fx.ts,
                    scope: Vec::new(),
                };
                alone(terms, placeholder, int())
            },
        ),
        (
            "the kind's type is `Key ts`, not a subtype of `Key us`",
            |fx, terms| {
                let placeholder = Kind::Placeholder {
                    occurrence: 0,
                    generator: Generator::Sequence,
                    rel: fx.ts,
                    scope: Vec::new(),
                };
                alone(terms, placeholder, key(fx.us, None))
            },
        ),
        (
            "a placeholder's scope holds a term that is not a variable",
            |fx, terms| {
                let c = one(terms);
                let placeholder = Kind::Placeholder {
                    occurrence: 0,
                    generator: Generator::Sequence,
                    rel: fx.ts,
                    scope: vec![c],
                };
                alone(terms, placeholder, key(fx.ts, None))
            },
        ),
    ]
}

/// Returns the refusals of calls, keys of values, `try` and empty sets.
fn kind_refusals() -> Vec<(&'static str, Build)> {
    vec![
        (
            "argument `n` is `Text`, not a subtype of `I64`",
            |fx, terms| {
                let w = word(terms);
                let call = Kind::Call {
                    func: fx.f,
                    type_args: Vec::new(),
                    args: vec![w],
                    site: Site(Span::default()),
                };
                alone(terms, call, int())
            },
        ),
        (
            "the kind's type is `Principal`, not a subtype of `I64`",
            |_, terms| alone(terms, Kind::Caller, int()),
        ),
        (
            "the key value is `Text`, not a subtype of `I64`",
            |fx, terms| {
                let w = word(terms);
                alone(terms, Kind::KeyOf(fx.ts, w), key(fx.ts, None))
            },
        ),
        ("an `Only` is never produced", |_, terms| {
            let e = terms.add(Kind::EmptySet, set(int()));
            alone(terms, Kind::Only(e), int())
        }),
        (
            "the kind's type is `Result I64 Fault`, not a subtype of `Result I64 Text`",
            |fx, terms| {
                let c = one(terms);
                let result = super::Build::data(fx.schema.prelude().result(), vec![int(), text()]);
                alone(terms, Kind::Try(c), result)
            },
        ),
        ("`Principal` takes 0 type arguments, not 1", |fx, terms| {
            let principal = super::Build::data(fx.schema.principal, vec![int()]);
            alone(terms, Kind::Caller, principal)
        }),
        ("`Fault` takes 0 type arguments, not 1", |fx, terms| {
            let c = one(terms);
            let fault = super::Build::data(fx.schema.prelude().fault(), vec![int()]);
            let result = super::Build::data(fx.schema.prelude().result(), vec![int(), fault]);
            alone(terms, Kind::Try(c), result)
        }),
        ("`Result` takes 2 type arguments, not 1", |fx, terms| {
            let c = one(terms);
            let result = super::Build::data(fx.schema.prelude().result(), vec![int()]);
            alone(terms, Kind::Try(c), result)
        }),
        ("an empty set is typed `Set⁺`", |_, terms| {
            alone(terms, Kind::EmptySet, Ty::NonEmpty(Box::new(int())))
        }),
    ]
}

/// Returns the refusals of groupings.
fn group_refusals() -> Vec<(&'static str, Build)> {
    vec![
        ("a grouping of a term that is not a set", |_, terms| {
            let x = terms.var("x", int());
            let c = one(terms);
            let group = Kind::Group {
                var: x,
                source: c,
                by: c,
            };
            let ty = set(Ty::Record(Fields::new([
                ("key".into(), int()),
                ("rows".into(), Ty::NonEmpty(Box::new(int()))),
            ])));
            alone(terms, group, ty)
        }),
        (
            "the grouping's element is `Text`, not a subtype of `I64`",
            |_, terms| {
                let x = terms.var("x", int());
                let c = one(terms);
                let source = terms.add(Kind::EmptySet, set(text()));
                let group = Kind::Group {
                    var: x,
                    source,
                    by: c,
                };
                let ty = set(Ty::Record(Fields::new([
                    ("key".into(), int()),
                    ("rows".into(), Ty::NonEmpty(Box::new(int()))),
                ])));
                alone(terms, group, ty)
            },
        ),
        (
            "the grouping is not a `Set` of `key` and `rows` records",
            |_, terms| {
                let x = terms.var("x", int());
                let c = one(terms);
                let source = terms.add(Kind::EmptySet, set(int()));
                let group = Kind::Group {
                    var: x,
                    source,
                    by: c,
                };
                alone(terms, group, set(int()))
            },
        ),
        (
            "the grouping is not a `Set` of `key` and `rows` records",
            |_, terms| {
                let x = terms.var("x", int());
                let c = one(terms);
                let source = terms.add(Kind::EmptySet, set(int()));
                let group = Kind::Group {
                    var: x,
                    source,
                    by: c,
                };
                let ty = Ty::NonEmpty(Box::new(Ty::Record(Fields::new([
                    ("key".into(), int()),
                    ("rows".into(), Ty::NonEmpty(Box::new(int()))),
                ]))));
                alone(terms, group, ty)
            },
        ),
        (
            "the grouping's key is `Text`, not a subtype of `I64`",
            |_, terms| {
                let x = terms.var("x", int());
                let by = word(terms);
                let source = terms.add(Kind::EmptySet, set(int()));
                let group = Kind::Group { var: x, source, by };
                let ty = set(Ty::Record(Fields::new([
                    ("key".into(), int()),
                    ("rows".into(), Ty::NonEmpty(Box::new(int()))),
                ])));
                alone(terms, group, ty)
            },
        ),
        ("the grouping's rows is `Text`, not `I64`", |_, terms| {
            let x = terms.var("x", int());
            let c = one(terms);
            let source = terms.add(Kind::EmptySet, set(int()));
            let group = Kind::Group {
                var: x,
                source,
                by: c,
            };
            let ty = set(Ty::Record(Fields::new([
                ("key".into(), int()),
                ("rows".into(), Ty::NonEmpty(Box::new(text()))),
            ])));
            alone(terms, group, ty)
        }),
    ]
}

/// Returns the refusals of tags, keys, aggregates, constructors and self-key fields.
fn shape_refusals() -> Vec<(&'static str, Build)> {
    vec![
        ("the node is `Tag Bool`, not `Tag T`", |fx, terms| {
            let (r, read) = row_var(fx, terms, None);
            let t = terms.add(Kind::Tag(read), Ty::Tag(Box::new(fx.bool())));
            (t, vec![r], t)
        }),
        (
            "the key's relation does not hold rows of `T`",
            |fx, terms| {
                let (r, read) = row_var(fx, terms, None);
                let t = terms.add(Kind::Key(read), key(fx.us, None));
                (t, vec![r], t)
            },
        ),
        (
            "the aggregate is `Option I64`, not a subtype of `I64`",
            |_, terms| {
                let x = terms.var("x", int());
                let source = terms.add(Kind::EmptySet, set(int()));
                let body = terms.add(Kind::Var(x), int());
                let agg = Kind::Agg {
                    op: Agg::Max,
                    nonempty: false,
                    var: x,
                    source,
                    body,
                };
                alone(terms, agg, int())
            },
        ),
        (
            "a nonempty range over a set that may be empty",
            |_, terms| {
                let x = terms.var("x", int());
                let source = terms.add(Kind::EmptySet, set(int()));
                let body = terms.add(Kind::Var(x), int());
                let agg = Kind::Agg {
                    op: Agg::Max,
                    nonempty: true,
                    var: x,
                    source,
                    body,
                };
                alone(terms, agg, int())
            },
        ),
        ("a set that may be empty is typed `Set⁺`", |_, terms| {
            let x = terms.var("x", int());
            let read = terms.add(Kind::Var(x), int());
            let source = terms.add(Kind::EmptySet, set(int()));
            let nonempty = Ty::NonEmpty(Box::new(int()));
            let one = terms.add(Kind::Singleton(read), nonempty.clone());
            alone(terms, Kind::For(x, source, one), nonempty)
        }),
        ("a set that may be empty is typed `Set⁺`", |_, terms| {
            let source = terms.add(Kind::EmptySet, set(int()));
            let nonempty = Ty::NonEmpty(Box::new(int()));
            alone(terms, Kind::Union(source, source), nonempty)
        }),
        ("a set that may be empty is typed `Set⁺`", |_, terms| {
            let x = terms.var("x", int());
            let read = terms.add(Kind::Var(x), int());
            let nonempty = Ty::NonEmpty(Box::new(int()));
            let count = one(terms);
            let one = terms.add(Kind::Singleton(count), nonempty.clone());
            let top = Kind::Top {
                count,
                keys: vec![(read, false)],
                var: x,
                source: one,
            };
            alone(terms, top, nonempty)
        }),
        ("the sum has no constructor 1", |_, terms| {
            let sum = Ty::Sum {
                ctors: Ctors::new([("P".into(), Fields::new([("a".into(), int())]))]),
                sel: None,
            };
            let ctor = Kind::Ctor {
                ctor: 1,
                fields: Vec::new(),
            };
            alone(terms, ctor, sum)
        }),
        ("field `a` is `Text`, not a subtype of `I64`", |_, terms| {
            let sum = Ty::Sum {
                ctors: Ctors::new([("P".into(), Fields::new([("a".into(), int())]))]),
                sel: None,
            };
            let w = word(terms);
            let ctor = Kind::Ctor {
                ctor: 0,
                fields: vec![("a".into(), w)],
            };
            alone(terms, ctor, sum)
        }),
        (
            "constructor 5 is past the 3 of the tag's sum",
            |fx, terms| {
                let ctor = Kind::Ctor {
                    ctor: 5,
                    fields: Vec::new(),
                };
                alone(terms, ctor, Ty::Tag(Box::new(fx.row(None))))
            },
        ),
        ("a tag constructor is not of a declared sum", |_, terms| {
            let ctor = Kind::Ctor {
                ctor: 0,
                fields: Vec::new(),
            };
            alone(terms, ctor, Ty::Tag(Box::new(int())))
        }),
        (
            "the own key is `Key ts.A`, not a subtype of `Key ts.B`",
            |fx, terms| {
                let (r, read) = row_var(fx, terms, Some(vec![0]));
                let field = Kind::Field(read, "id".into());
                let t = terms.add(field, key(fx.ts, Some(vec![1])));
                (t, vec![r], t)
            },
        ),
    ]
}

/// Returns the refusals of writes.
fn write_refusals() -> Vec<(&'static str, Build)> {
    vec![
        ("the rows of a write are not a set", |fx, terms| {
            let c = one(terms);
            alone(terms, Kind::Insert(fx.ts, c), Ty::Change)
        }),
        (
            "a row of the write is `I64`, not a subtype of `T`",
            |fx, terms| {
                let e = terms.add(Kind::EmptySet, set(int()));
                alone(terms, Kind::Delete(fx.ts, e), Ty::Change)
            },
        ),
        (
            "the new value of a `Replace` is not a function",
            |fx, terms| {
                let rows = terms.add(Kind::Rel(fx.ts, None), set(fx.row(None)));
                let c = one(terms);
                alone(terms, Kind::Replace(fx.ts, rows, c), Ty::Change)
            },
        ),
        (
            "a replaced row is `T`, not a subtype of `T.A`",
            |fx, terms| {
                let rows = terms.add(Kind::Rel(fx.ts, None), set(fx.row(None)));
                let (r, read) = row_var(fx, terms, Some(vec![0]));
                let ty = Ty::Fn(Box::new(fx.row(Some(vec![0]))), Box::new(fx.row(None)));
                let f = terms.add(Kind::Lam(r, read), ty);
                alone(terms, Kind::Replace(fx.ts, rows, f), Ty::Change)
            },
        ),
        ("a new value is `I64`, not a subtype of `T`", |fx, terms| {
            let rows = terms.add(Kind::Rel(fx.ts, None), set(fx.row(None)));
            let r = terms.var("r", fx.row(None));
            let c = one(terms);
            let f = terms.add(
                Kind::Lam(r, c),
                Ty::Fn(Box::new(fx.row(None)), Box::new(int())),
            );
            alone(terms, Kind::Replace(fx.ts, rows, f), Ty::Change)
        }),
    ]
}

/// Returns the refusals of upserts and blocks.
fn upsert_refusals() -> Vec<(&'static str, Build)> {
    vec![
        (
            "a proposed row is `T`, not a subtype of `T.A`",
            |fx, terms| {
                let rows = terms.add(Kind::EmptySet, set(fx.row(None)));
                let old = terms.var("old", fx.row(None));
                let new = terms.var("new", fx.row(Some(vec![0])));
                let otherwise = terms.add(Kind::Skip, Ty::Change);
                let upsert = Kind::Upsert {
                    rel: fx.ts,
                    rows,
                    on: Conflict::Key,
                    old,
                    new,
                    otherwise,
                    single: false,
                };
                alone(terms, upsert, Ty::Change)
            },
        ),
        (
            "the conflicting row is `I64`, not a subtype of `T`",
            |fx, terms| {
                let rows = terms.add(Kind::EmptySet, set(fx.row(None)));
                let old = terms.var("old", int());
                let new = terms.var("new", fx.row(None));
                let otherwise = terms.add(Kind::Skip, Ty::Change);
                let upsert = Kind::Upsert {
                    rel: fx.ts,
                    rows,
                    on: Conflict::Key,
                    old,
                    new,
                    otherwise,
                    single: false,
                };
                alone(terms, upsert, Ty::Change)
            },
        ),
        (
            "the conflict branch is `I64`, not `a write`",
            |fx, terms| {
                let rows = terms.add(Kind::EmptySet, set(fx.row(None)));
                let old = terms.var("old", fx.row(None));
                let new = terms.var("new", fx.row(None));
                let otherwise = one(terms);
                let upsert = Kind::Upsert {
                    rel: fx.ts,
                    rows,
                    on: Conflict::Key,
                    old,
                    new,
                    otherwise,
                    single: false,
                };
                alone(terms, upsert, Ty::Change)
            },
        ),
        (
            "a `LetBang` binds a write other than `Replace`, `Upsert` or `Rejects`",
            |_, terms| {
                let x = terms.var("x", int());
                let skip = terms.add(Kind::Skip, Ty::Change);
                let c = one(terms);
                alone(terms, Kind::LetBang(x, skip, c), int())
            },
        ),
    ]
}

/// Returns the refusals of keys, results, restrictions, anonymous constructors and primitive
/// operands.
fn operand_refusals() -> Vec<(&'static str, Build)> {
    vec![
        ("a key is `Set I64`, not ordered", |fx, terms| {
            let rows = terms.add(Kind::Rel(fx.ts, None), set(fx.row(None)));
            let r = terms.var("r", fx.row(None));
            let key = terms.add(Kind::EmptySet, set(int()));
            let count = one(terms);
            let top = Kind::Top {
                count,
                keys: vec![(key, false)],
                var: r,
                source: rows,
            };
            alone(terms, top, set(fx.row(None)))
        }),
        ("the take is `Text`, not `I64`", |fx, terms| {
            let rows = terms.add(Kind::Rel(fx.ts, None), set(fx.row(None)));
            let r = terms.var("r", fx.row(None));
            let take = Some(word(terms));
            let present = Kind::Present {
                var: r,
                source: rows,
                keys: Vec::new(),
                take,
                after: None,
            };
            alone(terms, present, set(fx.row(None)))
        }),
        ("the position after is not an `Option`", |fx, terms| {
            let rows = terms.add(Kind::Rel(fx.ts, None), set(fx.row(None)));
            let r = terms.var("r", fx.row(None));
            let read = terms.add(Kind::Var(r), fx.row(None));
            let key = terms.add(Kind::Field(read, "x".into()), int());
            let after = Some(one(terms));
            let present = Kind::Present {
                var: r,
                source: rows,
                keys: vec![(key, false)],
                take: None,
                after,
            };
            alone(terms, present, set(fx.row(None)))
        }),
        ("a restriction of a set of other than a sum", |_, terms| {
            let e = terms.add(Kind::EmptySet, set(int()));
            alone(terms, Kind::Restrict(e, vec![0]), set(int()))
        }),
        ("constructor 0 is not one of the node's type", |_, terms| {
            let sum = Ty::Sum {
                ctors: Ctors::new([
                    ("A".into(), Fields::default()),
                    ("B".into(), Fields::default()),
                ]),
                sel: Some(vec![1]),
            };
            let ctor = Kind::Ctor {
                ctor: 0,
                fields: Vec::new(),
            };
            alone(terms, ctor, sum)
        }),
        ("`Eq` does not take `I64` and `Text`", |fx, terms| {
            let (a, b) = (one(terms), word(terms));
            alone(terms, Kind::Prim(Prim::Eq, vec![a, b]), fx.bool())
        }),
        ("`Micros` does not take `Text`", |_, terms| {
            let w = word(terms);
            alone(
                terms,
                Kind::Prim(Prim::Micros, vec![w]),
                Ty::Base(Base::Duration),
            )
        }),
        (
            "`Rescale` is `Decimal 1`, not a subtype of `Decimal 2`",
            |_, terms| {
                let d = terms.add(Kind::Const(Const::Int(5)), Ty::Base(Base::Decimal(0)));
                let scale = one(terms);
                alone(
                    terms,
                    Kind::Prim(Prim::Rescale, vec![d, scale]),
                    Ty::Base(Base::Decimal(2)),
                )
            },
        ),
        (
            "`Convert { checked: false }` takes no `I64` to `Decimal 2`",
            |_, terms| {
                let x = one(terms);
                alone(
                    terms,
                    Kind::Prim(Prim::Convert { checked: false }, vec![x]),
                    Ty::Base(Base::Decimal(2)),
                )
            },
        ),
    ]
}

#[test]
fn a_node_its_children_do_not_type_is_built_at_unit_and_marks_the_arena_broken() {
    let fx = Fixture::new();
    let mut terms = Terms::default();
    let mut b = super::Build::new(&fx.schema, &mut terms);
    let c = b.constant(Const::Int(1), int());
    let k = b.key(c, fx.ts);
    b.unit();
    assert_eq!(&Ty::Unit, terms.ty(k));
    assert_eq!(
        Some((k, "`key` of `I64`".to_string())),
        terms.broken().map(|e| (e.at(), e.reason().to_string()))
    );
}

#[test]
fn validate_placed_refuses_each_term_out_of_place() {
    let fx = Fixture::new();
    let mut terms = Terms::default();
    let inserted = Kind::Transition(Transition::Inserted, fx.ts, None);
    let transition = terms.add(inserted, set(fx.row(None)));
    let rows = terms.add(Kind::Rel(fx.ts, None), set(fx.row(None)));
    let r = terms.var("r", fx.row(None));
    let present = Kind::Present {
        var: r,
        source: rows,
        keys: Vec::new(),
        take: None,
        after: None,
    };
    let present = terms.add(present, set(fx.row(None)));
    let nested = terms.add(Kind::IsEmpty(present), fx.bool());
    let x = terms.var("x", Ty::Param(0));
    let param = terms.add(Kind::Var(x), Ty::Param(0));
    let got = |root: Tm, at: Body| {
        validate_placed(&terms, &[root], at).map_err(|e| (e.at(), e.reason().to_string()))
    };
    let refused = |at: Tm, reason: &str| Err((at, reason.to_string()));
    assert_eq!(
        refused(
            transition,
            "a `Transition` outside the body of a constraint"
        ),
        got(transition, Body::Plain)
    );
    assert_eq!(
        refused(present, "a `Present` nested in another term"),
        got(nested, Body::Plain)
    );
    assert_eq!(
        refused(
            param,
            "a type names a type parameter its body does not have"
        ),
        got(param, Body::Plain)
    );
    assert_eq!(Ok(()), got(transition, Body::Constraint));
    assert_eq!(Ok(()), got(present, Body::Plain));
    assert_eq!(
        refused(
            param,
            "a type names a type parameter its body does not have"
        ),
        got(param, Body::Generic(0))
    );
    assert_eq!(Ok(()), got(param, Body::Generic(1)));
}

#[test]
fn validate_refuses_arithmetic_over_a_type_parameter_without_its_num_bound() {
    let fx = Fixture::new();
    let mut terms = Terms::default();
    let x = terms.var("x", Ty::Param(0));
    let a = terms.add(Kind::Var(x), Ty::Param(0));
    let b = terms.add(Kind::Var(x), Ty::Param(0));
    let sum = terms.add(Kind::Prim(Prim::Add, vec![a, b]), Ty::Param(0));
    let roots = [(sum, vec![x])];
    let got = |bounds: Vec<Bound>| {
        let params = [("T".to_string(), bounds)];
        validate_bounded(&fx.schema, &terms, &roots, Bounds::Declared(&params))
            .map(drop)
            .map_err(|e| (e.at(), e.reason().to_string()))
    };
    let refused = "`Add` does not take `t0` and `t0`".to_string();
    assert_eq!(Err((sum, refused)), got(vec![Bound::Ord]));
    assert_eq!(Ok(()), got(vec![Bound::Num]));
}

#[test]
fn a_dereference_admitting_fewer_constructors_than_its_key_is_typed_at_their_rows() {
    let fx = Fixture::new();
    let mut terms = Terms::default();
    let k = terms.var("k", key(fx.ts, None));
    let mut b = super::Build::new(&fx.schema, &mut terms);
    let read = b.var(k);
    let whole = b.deref(read, false);
    let narrowed = b.deref_within(read, false, Some(vec![0, 1]));
    assert_eq!(
        (
            &Kind::Deref {
                key: read,
                reference: false,
                admits: None
            },
            &fx.row(None)
        ),
        (terms.kind(whole), terms.ty(whole))
    );
    assert_eq!(
        (
            &Kind::Deref {
                key: read,
                reference: false,
                admits: Some(vec![0, 1])
            },
            &fx.row(Some(vec![0, 1]))
        ),
        (terms.kind(narrowed), terms.ty(narrowed))
    );
    assert_eq!(
        Ok(()),
        validate(&fx.schema, &terms, &[(narrowed, vec![k])])
            .map(drop)
            .map_err(|e| e.reason().to_string())
    );
}

#[test]
fn validate_refuses_each_broken_invariant_at_the_node_that_breaks_it() {
    let fx = Fixture::new();
    let cases = [
        binding_refusals(),
        data_refusals(),
        value_refusals(),
        key_refusals(),
        kind_refusals(),
        generator_refusals(),
        group_refusals(),
        shape_refusals(),
        former_refusals(),
        write_refusals(),
        upsert_refusals(),
        operand_refusals(),
    ]
    .concat();
    let mut differ = Vec::new();
    for (reason, build) in &cases {
        let mut terms = Terms::default();
        let (root, params, at) = build(&fx, &mut terms);
        let want = Err((at, reason.to_string()));
        let got = validate(&fx.schema, &terms, &[(root, params)])
            .map(drop)
            .map_err(|e| (e.at(), e.reason().to_string()));
        if got != want {
            differ.push(format!("{reason}: {got:?}"));
        }
    }
    assert_eq!(Vec::<String>::new(), differ);
    assert_eq!(94, cases.len());
}

/// Returns each primitive with the number of operands it takes.
/// Returns the primitive after `p` in a walk over every primitive, the first when `p` is `None`.
fn after(p: Option<Prim>) -> Option<Prim> {
    let file = |format| Prim::ReadFile { format, pins: None };
    match p {
        None => Some(Prim::Add),
        Some(Prim::Add) => Some(Prim::Sub),
        Some(Prim::Sub) => Some(Prim::Mul),
        Some(Prim::Mul) => Some(Prim::Div),
        Some(Prim::Div) => Some(Prim::Rem),
        Some(Prim::Rem) => Some(Prim::Neg),
        Some(Prim::Neg) => Some(Prim::Concat),
        Some(Prim::Concat) => Some(Prim::Eq),
        Some(Prim::Eq) => Some(Prim::Ne),
        Some(Prim::Ne) => Some(Prim::Lt),
        Some(Prim::Lt) => Some(Prim::Le),
        Some(Prim::Le) => Some(Prim::Gt),
        Some(Prim::Gt) => Some(Prim::Ge),
        Some(Prim::Ge) => Some(Prim::CheckedAdd),
        Some(Prim::CheckedAdd) => Some(Prim::CheckedSub),
        Some(Prim::CheckedSub) => Some(Prim::CheckedMul),
        Some(Prim::CheckedMul) => Some(Prim::CheckedDiv),
        Some(Prim::CheckedDiv) => Some(Prim::CheckedRem),
        Some(Prim::CheckedRem) => Some(Prim::CheckedNeg),
        Some(Prim::CheckedNeg) => Some(Prim::DecimalDiv),
        Some(Prim::DecimalDiv) => Some(Prim::Round),
        Some(Prim::Round) => Some(Prim::Rescale),
        Some(Prim::Rescale) => Some(Prim::Abs),
        Some(Prim::Abs) => Some(Prim::Convert { checked: false }),
        Some(Prim::Convert { checked: false }) => Some(Prim::Convert { checked: true }),
        Some(Prim::Convert { checked: true }) => Some(Prim::Wrap),
        Some(Prim::Wrap) => Some(Prim::Unwrap),
        Some(Prim::Unwrap) => Some(Prim::KeyValue),
        Some(Prim::KeyValue) => Some(Prim::ParseUuid),
        Some(Prim::ParseUuid) => Some(Prim::ToText),
        Some(Prim::ToText) => Some(Prim::BytesLen),
        Some(Prim::BytesLen) => Some(Prim::ScalarLen),
        Some(Prim::ScalarLen) => Some(Prim::GraphemeLen),
        Some(Prim::GraphemeLen) => Some(Prim::StartsWith),
        Some(Prim::StartsWith) => Some(Prim::EndsWith),
        Some(Prim::EndsWith) => Some(Prim::Contains),
        Some(Prim::Contains) => Some(Prim::Matches),
        Some(Prim::Matches) => Some(Prim::Lower),
        Some(Prim::Lower) => Some(Prim::Upper),
        Some(Prim::Upper) => Some(Prim::Fold),
        Some(Prim::Fold) => Some(Prim::Collate),
        Some(Prim::Collate) => Some(Prim::Utf8),
        Some(Prim::Utf8) => Some(Prim::Bytes),
        Some(Prim::Bytes) => Some(Prim::Micros),
        Some(Prim::Micros) => Some(Prim::Millis),
        Some(Prim::Millis) => Some(Prim::Seconds),
        Some(Prim::Seconds) => Some(Prim::Minutes),
        Some(Prim::Minutes) => Some(Prim::Hours),
        Some(Prim::Hours) => Some(Prim::Days),
        Some(Prim::Days) => Some(Prim::Weeks),
        Some(Prim::Weeks) => Some(Prim::Months),
        Some(Prim::Months) => Some(Prim::Years),
        Some(Prim::Years) => Some(Prim::AddPeriod),
        Some(Prim::AddPeriod) => Some(Prim::Zoned),
        Some(Prim::Zoned) => Some(Prim::InZone),
        Some(Prim::InZone) => Some(Prim::ToInstant),
        Some(Prim::ToInstant) => Some(Prim::Span),
        Some(Prim::Span) => Some(Prim::Start),
        Some(Prim::Start) => Some(Prim::End),
        Some(Prim::End) => Some(Prim::Overlaps),
        Some(Prim::Overlaps) => Some(Prim::Covers),
        Some(Prim::Covers) => Some(Prim::Parse),
        Some(Prim::Parse) => Some(Prim::Print),
        Some(Prim::Print) => Some(file(FileFormat::Csv)),
        Some(Prim::ReadFile { format, .. }) => match format {
            FileFormat::Csv => Some(file(FileFormat::Ndjson)),
            FileFormat::Ndjson => Some(file(FileFormat::Parquet)),
            FileFormat::Parquet => Some(file(FileFormat::Arrow)),
            FileFormat::Arrow => None,
        },
    }
}

fn every_prim() -> Vec<(Prim, usize)> {
    let prims = std::iter::successors(after(None), |p| after(Some(p.clone())));
    prims
        .map(|p| {
            let n = match p {
                Prim::Neg
                | Prim::Abs
                | Prim::CheckedNeg
                | Prim::Convert { .. }
                | Prim::Wrap
                | Prim::Unwrap
                | Prim::KeyValue
                | Prim::ParseUuid
                | Prim::ToText
                | Prim::BytesLen
                | Prim::ScalarLen
                | Prim::GraphemeLen
                | Prim::Lower
                | Prim::Upper
                | Prim::Fold
                | Prim::Utf8
                | Prim::Bytes
                | Prim::Micros
                | Prim::Millis
                | Prim::Seconds
                | Prim::Minutes
                | Prim::Hours
                | Prim::Days
                | Prim::Weeks
                | Prim::Months
                | Prim::Years
                | Prim::ToInstant
                | Prim::Start
                | Prim::End
                | Prim::Parse
                | Prim::Print
                | Prim::ReadFile { .. } => 1,
                Prim::Add
                | Prim::Sub
                | Prim::Mul
                | Prim::Div
                | Prim::Rem
                | Prim::Concat
                | Prim::Eq
                | Prim::Ne
                | Prim::Lt
                | Prim::Le
                | Prim::Gt
                | Prim::Ge
                | Prim::CheckedAdd
                | Prim::CheckedSub
                | Prim::CheckedMul
                | Prim::CheckedDiv
                | Prim::CheckedRem
                | Prim::Rescale
                | Prim::StartsWith
                | Prim::EndsWith
                | Prim::Contains
                | Prim::Matches
                | Prim::Collate
                | Prim::InZone
                | Prim::Span
                | Prim::Overlaps
                | Prim::Covers => 2,
                Prim::Round | Prim::AddPeriod | Prim::Zoned => 3,
                Prim::DecimalDiv => 4,
            };
            (p, n)
        })
        .collect()
}

#[test]
fn validate_refuses_every_primitive_over_operands_of_a_function_type() {
    let fx = Fixture::new();
    let f = "`I64 -> I64`";
    let want = |p: Prim| match p {
        Prim::Eq | Prim::Ne | Prim::Lt | Prim::Le | Prim::Gt | Prim::Ge => {
            format!("`{p:?}` compares functions")
        }
        Prim::Convert { checked: false } => format!("`{p:?}` takes no {f} to `I64`"),
        Prim::Convert { checked: true } => format!("`{p:?}` takes no {f} to `Option I64`"),
        Prim::Span => format!("`Span` orders {f}, which has no order"),
        Prim::Add
        | Prim::Sub
        | Prim::Mul
        | Prim::Div
        | Prim::Rem
        | Prim::Concat
        | Prim::CheckedAdd
        | Prim::CheckedSub
        | Prim::CheckedMul
        | Prim::CheckedDiv
        | Prim::CheckedRem
        | Prim::DecimalDiv
        | Prim::StartsWith
        | Prim::EndsWith
        | Prim::Contains
        | Prim::Matches
        | Prim::Collate
        | Prim::AddPeriod
        | Prim::Zoned
        | Prim::InZone
        | Prim::Overlaps
        | Prim::Covers => format!("`{p:?}` does not take {f} and {f}"),
        _ => format!("`{p:?}` does not take {f}"),
    };
    let mut differ = Vec::new();
    for (p, n) in every_prim() {
        let mut terms = Terms::default();
        let fn_ty = Ty::Fn(Box::new(int()), Box::new(int()));
        let x = terms.var("f", fn_ty.clone());
        let args: Vec<Tm> = (0..n)
            .map(|_| terms.add(Kind::Var(x), fn_ty.clone()))
            .collect();
        let ty = match p {
            Prim::Convert { checked: true } => fx.option(int()),
            _ => int(),
        };
        let t = terms.add(Kind::Prim(p.clone(), args), ty);
        let got = validate(&fx.schema, &terms, &[(t, vec![x])])
            .map(drop)
            .map_err(|e| (e.at(), e.reason().to_string()));
        if got != Err((t, want(p.clone()))) {
            differ.push(format!("{p:?}: {got:?}"));
        }
    }
    assert_eq!(Vec::<String>::new(), differ);
    assert_eq!(67, every_prim().len());
}

/// A builder of the roots of one accepted case, each with its parameters.
type Accepted = fn(&Fixture, &mut Terms) -> Vec<(Tm, Vec<Var>)>;

#[test]
fn validate_accepts_each_term_at_the_wider_type_its_rule_allows() {
    let fx = Fixture::new();
    let cases: [(&str, Accepted); 5] = [
        (
            "a self key field at the key of the row's constructor set",
            |fx, terms| {
                let (r, read) = row_var(fx, terms, Some(vec![0]));
                let field = terms.add(Kind::Field(read, "id".into()), key(fx.ts, Some(vec![0])));
                vec![(field, vec![r])]
            },
        ),
        ("a parameter read at its type", |_, terms| {
            let y = terms.var("y", int());
            vec![(terms.add(Kind::Var(y), int()), vec![y])]
        }),
        ("a lambda at a wider result", |fx, terms| {
            let x = terms.var("x", fx.row(Some(vec![0])));
            let read = terms.add(Kind::Var(x), fx.row(Some(vec![0])));
            let ty = Ty::Fn(Box::new(fx.row(Some(vec![0]))), Box::new(fx.row(None)));
            vec![(terms.add(Kind::Lam(x, read), ty), Vec::new())]
        }),
        ("a grouping at a wider key than its by", |fx, terms| {
            let (r, read) = row_var(fx, terms, Some(vec![0]));
            let by = terms.add(Kind::Field(read, "id".into()), key(fx.ts, Some(vec![0])));
            let source = terms.add(Kind::EmptySet, set(int()));
            let x = terms.var("x", int());
            let group = Kind::Group { var: x, source, by };
            let ty = set(Ty::Record(Fields::new([
                ("key".into(), key(fx.ts, None)),
                ("rows".into(), Ty::NonEmpty(Box::new(int()))),
            ])));
            vec![(terms.add(group, ty), vec![r])]
        }),
        (
            "a min over a nonempty source at its body's type or an option of it",
            |fx, terms| {
                let option = super::Build::data(fx.schema.prelude().option(), vec![int()]);
                let mut roots = Vec::new();
                for (nonempty, ty) in [(true, int()), (false, option)] {
                    let x = terms.var("x", int());
                    let r = terms.var("s", Ty::NonEmpty(Box::new(int())));
                    let source = terms.add(Kind::Var(r), Ty::NonEmpty(Box::new(int())));
                    let body = terms.add(Kind::Var(x), int());
                    let agg = Kind::Agg {
                        op: Agg::Min,
                        nonempty,
                        var: x,
                        source,
                        body,
                    };
                    roots.push((terms.add(agg, ty), vec![r]));
                }
                roots
            },
        ),
    ];
    for (what, build) in cases {
        let mut terms = Terms::default();
        let roots = build(&fx, &mut terms);
        let got = validate(&fx.schema, &terms, &roots).map(drop);
        assert_eq!(Ok(()), got.map_err(|e| e.reason().to_string()), "{what}");
    }
}

#[test]
fn validate_normal_refuses_each_term_the_normal_form_excludes() {
    let fx = Fixture::new();
    let normal: [(&str, Build); 6] = [
        ("`x` is bound by two terms", |_, terms| {
            let x = terms.var("x", int());
            let empty = terms.add(Kind::EmptySet, set(int()));
            let read = terms.add(Kind::Var(x), int());
            let body = terms.add(Kind::Singleton(read), set(int()));
            let inner = terms.add(Kind::For(x, empty, body), set(int()));
            let outer = terms.add(Kind::For(x, empty, inner), set(int()));
            (outer, Vec::new(), inner)
        }),
        ("a `Lam` remains", |_, terms| {
            let x = terms.var("x", int());
            let read = terms.add(Kind::Var(x), int());
            let ty = Ty::Fn(Box::new(int()), Box::new(int()));
            alone(terms, Kind::Lam(x, read), ty)
        }),
        ("an `App` remains", |_, terms| {
            let x = terms.var("x", int());
            let read = terms.add(Kind::Var(x), int());
            let ty = Ty::Fn(Box::new(int()), Box::new(int()));
            let lam = terms.add(Kind::Lam(x, read), ty);
            let c = one(terms);
            alone(terms, Kind::App(lam, c), int())
        }),
        ("a call of a schema function remains", |fx, terms| {
            let c = one(terms);
            let call = Kind::Call {
                func: fx.f,
                type_args: Vec::new(),
                args: vec![c],
                site: Site(Span::default()),
            };
            alone(terms, call, int())
        }),
        ("an `Only` remains", |_, terms| {
            let e = terms.add(Kind::EmptySet, set(int()));
            alone(terms, Kind::Only(e), int())
        }),
        (
            "the new value of a `Replace` is not a `Lam`",
            |fx, terms| {
                let rows = terms.add(Kind::Rel(fx.ts, None), set(fx.row(None)));
                let r = terms.var("r", fx.row(None));
                let read = terms.add(Kind::Var(r), fx.row(None));
                let t = terms.add(Kind::Replace(fx.ts, rows, read), Ty::Change);
                (t, vec![r], t)
            },
        ),
    ];
    let mut differ = Vec::new();
    for (reason, build) in &normal {
        let mut terms = Terms::default();
        let (root, params, at) = build(&fx, &mut terms);
        let want = Err((at, reason.to_string()));
        let got = validate_normal(&fx.schema, &terms, &[(root, params)])
            .map_err(|e| (e.at(), e.reason().to_string()));
        if got != want {
            differ.push(format!("{reason}: {got:?}"));
        }
    }
    assert_eq!(Vec::<String>::new(), differ);
    assert_eq!(6, normal.len());
}

#[test]
fn validate_normal_accepts_the_new_value_function_of_a_replace() {
    let fx = Fixture::new();
    let mut terms = Terms::default();
    let rows = terms.add(Kind::Rel(fx.ts, None), set(fx.row(None)));
    let r = terms.var("r", fx.row(None));
    let read = terms.add(Kind::Var(r), fx.row(None));
    let ty = Ty::Fn(Box::new(fx.row(None)), Box::new(fx.row(None)));
    let lam = terms.add(Kind::Lam(r, read), ty);
    let t = terms.add(Kind::Replace(fx.ts, rows, lam), Ty::Change);
    let roots = [(t, Vec::new())];
    assert_eq!(Ok(()), validate_normal(&fx.schema, &terms, &roots));
    assert_eq!(Ok(()), validate(&fx.schema, &terms, &roots).map(drop));
}

#[test]
fn a_case_rebuilt_over_a_narrower_scrutinee_keeps_only_the_arms_of_its_constructors() {
    let fx = Fixture::new();
    let mut terms = Terms::default();
    let (_, wide) = row_var(&fx, &mut terms, None);
    let narrow = terms.var("n", fx.row(Some(vec![0, 2])));
    let arms: Vec<CaseArm<Tm>> = (0..3)
        .map(|c| {
            let x = terms.var("x", fx.row(Some(vec![c])));
            let body = terms.add(Kind::Const(Const::Int(i128::from(c))), int());
            CaseArm {
                ctor: c,
                var: x,
                body,
            }
        })
        .collect();
    let mut b = super::Build::new(&fx.schema, &mut terms);
    let case = b.case(wide, arms.clone(), int());
    let read = b.var(narrow);
    let mut children = vec![read];
    children.extend(arms.iter().map(|a| a.body));
    let rebuilt = b.rebuild_kept(case, &children);
    assert_eq!(
        &Kind::Case {
            scrutinee: read,
            arms: vec![arms[0], arms[2]],
        },
        terms.kind(rebuilt)
    );
    assert_eq!(&int(), terms.ty(rebuilt));
}

#[test]
fn substituting_rebuilds_the_terms_above_an_image_and_shares_the_rest() {
    let fx = Fixture::new();
    let mut terms = Terms::default();
    let x = terms.var("x", int());
    let y = terms.var("y", int());
    let mut b = super::Build::new(&fx.schema, &mut terms);
    let read = b.var(x);
    let left = b.singleton(read, set(int()));
    let right = b.singleton(read, set(int()));
    let both = b.union(left, right, set(int()));
    let one = b.constant(Const::Int(1), int());
    let kept = b.singleton(one, set(int()));
    let root = b.union(both, kept, set(int()));
    let before = terms.clone();
    let mut images = 0;
    let s = terms.substitute(&fx.schema, root, |terms, t, _| {
        matches!(terms.kind(t), Kind::Var(v) if *v == x).then(|| {
            images += 1;
            super::Build::new(&fx.schema, terms).var(y)
        })
    });
    assert_eq!(images, 1);
    assert!(
        terms.iter().take(before.len()).eq(before.iter()),
        "a node of the arena changed"
    );
    let &Kind::Union(new_both, new_kept) = terms.kind(s) else {
        panic!("the root stays a union: {:?}", terms.kind(s));
    };
    assert_eq!(new_kept, kept);
    let &Kind::Union(l, r) = terms.kind(new_both) else {
        panic!("the left side stays a union: {:?}", terms.kind(new_both));
    };
    let (&Kind::Singleton(a), &Kind::Singleton(c)) = (terms.kind(l), terms.kind(r)) else {
        panic!("both sides stay singletons");
    };
    assert_eq!(a, c);
    assert_eq!(*terms.kind(a), Kind::Var(y));
}

#[test]
fn substituting_without_an_image_keeps_the_root() {
    let fx = Fixture::new();
    let mut terms = Terms::default();
    let one = one(&mut terms);
    let root = super::Build::new(&fx.schema, &mut terms).singleton(one, set(int()));
    let len = terms.len();
    assert_eq!(terms.substitute(&fx.schema, root, |_, _, _| None), root);
    assert_eq!(terms.len(), len);
}

#[test]
fn an_image_outside_the_type_of_the_term_it_replaces_breaks_the_arena_at_the_image() {
    let fx = Fixture::new();
    let mut terms = Terms::default();
    let x = terms.var("x", int());
    let w = terms.var("w", text());
    let mut b = super::Build::new(&fx.schema, &mut terms);
    let read = b.var(x);
    let root = b.singleton(read, set(int()));
    let mut image = None;
    terms.substitute(&fx.schema, root, |terms, t, _| {
        matches!(terms.kind(t), Kind::Var(v) if *v == x).then(|| {
            let s = super::Build::new(&fx.schema, terms).var(w);
            image = Some(s);
            s
        })
    });
    let broken = terms.broken().expect("the arena is broken");
    assert_eq!(Some(broken.at()), image);
    assert_eq!(
        broken.reason(),
        format!("the image of {read:?} is `Text`, not a subtype of `I64`")
    );
}

#[test]
fn a_rebuilt_transport_field_stays_a_transport() {
    let fx = Fixture::new();
    let mut terms = Terms::default();
    let r = terms.var("r", fx.row(None));
    let r2 = terms.var("r2", fx.row(None));
    let mut b = super::Build::new(&fx.schema, &mut terms);
    let read = b.var(r);
    let field = b.transport_field(read, "id");
    let s = terms.substitute(&fx.schema, field, |terms, t, _| {
        matches!(terms.kind(t), Kind::Var(v) if *v == r)
            .then(|| super::Build::new(&fx.schema, terms).var(r2))
    });
    assert_ne!(s, field);
    assert!(terms.is_transport(s));
}

impl Terms {
    /// Returns `depth` nested `if`s on `test` over `leaf`, each holding the one below as both
    /// branches.
    pub(crate) fn doubled(&mut self, test: Tm, leaf: Tm, depth: u32) -> Tm {
        let ty = self.ty(leaf).clone();
        (0..depth).fold(leaf, |t, _| self.add(Kind::If(test, t, t), ty.clone()))
    }

    /// Returns the number of terms under `t`, `t` included, counting a shared term once per path
    /// to it, or `None` past `limit`.
    pub(crate) fn tree_size(&self, t: Tm, limit: usize) -> Option<usize> {
        let mut n = 0;
        let mut stack = vec![t];
        while let Some(s) = stack.pop() {
            n += 1;
            if n > limit {
                return None;
            }
            stack.extend(self.children(s));
        }
        Some(n)
    }
}
