//! Build a checked schema with rows and an interpreter from text.

use std::collections::BTreeMap;

use adtb_lang::ast::{AdhocItem, BundleItem, ExampleItem};
use adtb_lang::check::{
    Checker, Compiled, Program, check_adhoc, check_query, check_schema, check_txn,
};
use adtb_lang::parse::{Options, parse_adhoc, parse_example, parse_schema, parse_type};
use adtb_lang::resolve::Visible;
use adtb_lang::schema::{Committed, States, ValueDef, build, build_with};
use adtb_lang::span::FileId;
use adtb_lang::types::{RelId, Ty, TypeId};
use adtb_reference::{
    Abort, Database, Fault, InMemory, Interpreter, Outcome, Rejection, Stage, Supply, Value,
};

#[derive(Debug)]
pub struct Fixture {
    decls: Option<String>,
    compiled: Compiled,
    pub db: Database,
    pub supply: Supply,
    /// The constructors not open for writes.
    pub closed: BTreeMap<(TypeId, u32), Stage>,
    /// The files a file scan reads.
    pub files: InMemory,
}

impl Fixture {
    /// Build the schema `src` declares, a module file without its `module` line.
    pub fn new(src: &str) -> Fixture {
        let text = format!("module app\n{src}");
        let file = parse_schema(&text, Options::default())
            .ok()
            .unwrap_or_else(|ds| panic!("the schema does not parse: {ds:?}"));
        let schema = build(&[(FileId(0), file)])
            .unwrap_or_else(|ds| panic!("the schema does not build: {ds:?}"));
        Fixture {
            decls: Some(src.to_owned()),
            compiled: check_schema(schema)
                .unwrap_or_else(|ds| panic!("the schema does not check: {ds:?}")),
            db: Database::new(),
            supply: Supply::default(),
            closed: BTreeMap::new(),
            files: InMemory::default(),
        }
    }

    /// Returns the fixture of a checked schema holding no row.
    pub fn of_schema(compiled: Compiled) -> Fixture {
        Fixture {
            decls: None,
            compiled,
            db: Database::new(),
            supply: Supply::default(),
            closed: BTreeMap::new(),
            files: InMemory::default(),
        }
    }

    /// Returns the declarations of module `app` the fixture was made from, `None` for one made
    /// by [`Fixture::of_schema`].
    pub fn decls(&self) -> Option<&str> {
        self.decls.as_deref()
    }

    pub fn compiled(&self) -> &Compiled {
        &self.compiled
    }

    pub fn schema(&self) -> &Committed {
        self.compiled.committed()
    }

    pub fn program(&self) -> &Program {
        self.compiled.program()
    }

    /// Rebuild the schema with constructor `c` of relation `rel` in write state `stage`, its ids
    /// unchanged.
    ///
    /// Preconditions: the fixture was made by [`Fixture::new`].
    pub fn stage_relation(&mut self, (rel, c): (RelId, u32), stage: adtb_lang::schema::Stage) {
        let ids = self.schema().ids();
        let def = self.schema().relation(rel).elem_def;
        let key = (
            ids.relation_id(rel).expect("the relation has an id"),
            self.ctor_id(def, c),
        );
        self.restage(|states| {
            states.set_relation(key.0, key.1, stage);
        });
    }

    /// Rebuild the schema with constructor `c` of type `t` in write state `stage` as a value, its
    /// ids unchanged.
    ///
    /// Preconditions: the fixture was made by [`Fixture::new`].
    pub fn stage_value(&mut self, (t, c): (TypeId, u32), stage: adtb_lang::schema::Stage) {
        let key = self.ctor_id(t, c);
        self.restage(|states| {
            states.set_value(key, stage);
        });
    }

    fn ctor_id(&self, t: TypeId, c: u32) -> adtb_lang::ids::CatCtorId {
        let c = self
            .schema()
            .ty(t)
            .ctor_at(c)
            .expect("a constructor of the type");
        self.schema()
            .ids()
            .ctor_id(c)
            .expect("the constructor has an id")
    }

    fn restage(&mut self, change: impl FnOnce(&mut States)) {
        let decls = self
            .decls
            .as_deref()
            .expect("a fixture made from declarations");
        let file = parse_schema(&format!("module app\n{decls}"), Options::default())
            .ok()
            .expect("the fixture's schema parses");
        let mut states = self.schema().states();
        change(&mut states);
        let ids = self.schema().ids().clone();
        let schema = build_with(&[(FileId(0), file)], &[], &|_| ids.clone(), &states)
            .unwrap_or_else(|ds| panic!("the fixture's schema does not build: {ds:?}"));
        self.compiled = checked(schema);
    }

    /// Returns the declared type `name` of the module and the index of its constructor `ctor`.
    pub fn ctor(&self, name: &str, ctor: &str) -> (TypeId, u32) {
        let t = self.schema().modules
            [self.schema().module_named("app").expect("the module").0 as usize]
            .types[name];
        let c = self
            .schema()
            .ty(t)
            .ctor_index(ctor)
            .expect("the constructor");
        (t, c)
    }

    pub fn rel(&self, name: &str) -> RelId {
        let m = self.schema().module_named("app").expect("the module");
        match self.schema().module(m).values.get(name) {
            Some(&ValueDef::Relation(r)) => r,
            _ => panic!("no relation `{name}`"),
        }
    }

    pub fn interp(&self) -> Interpreter<'_> {
        Interpreter::new(self.schema(), self.program(), &self.db)
            .with_closed(self.closed.clone())
            .with_files(&self.files)
    }

    /// Add to relation `rel` the rows the set expression `rows` denotes.
    pub fn rows(&mut self, rel: &str, rows: &str) {
        self.rows_with(rel, rows, &[]);
    }

    /// Add to relation `rel` the rows the set expression `rows` denotes over `params`.
    pub fn rows_with(&mut self, rel: &str, rows: &str, params: &[(&str, &str, Value)]) {
        let r = self.rel(rel);
        let Ok(Value::Set(s)) = self.eval_with(rows, params) else {
            panic!("`{rows}` is not a set")
        };
        for row in s {
            let c = row.tag().expect("a row is a constructor value");
            self.db.entry((r, c)).or_default().insert(row);
        }
    }

    /// Returns the type `text` names in the fixture's schema.
    pub fn ty(&self, text: &str) -> Ty {
        let parsed = parse_type(text, Options::default())
            .ok()
            .unwrap_or_else(|_| panic!("`{text}` is not a type"));
        Checker::of_adhoc(self.schema(), Visible::all(self.schema()))
            .resolve_type(&parsed, adtb_lang::schema::FnTypes::Allowed)
            .unwrap_or_else(|d| panic!("`{text}`: {}", d.message))
    }

    /// Evaluate the one statement of ad hoc text `text`, each parameter given as name, type and
    /// value.
    pub fn eval_with(&self, text: &str, params: &[(&str, &str, Value)]) -> Result<Value, Abort> {
        let items: Vec<AdhocItem> = parse_adhoc(text, Options::default())
            .ok()
            .unwrap_or_else(|ds| panic!("`{text}` does not parse: {ds:?}"));
        let tys: BTreeMap<String, Ty> = params
            .iter()
            .map(|(n, t, _)| (n.to_string(), self.ty(t)))
            .collect();
        let adhoc = check_adhoc(&self.compiled, &items, &tys)
            .unwrap_or_else(|ds| panic!("`{text}` does not check: {ds:?}"));
        let [item] = adhoc.items.as_slice() else {
            panic!("`{text}` holds one statement")
        };
        let bound: Vec<_> = params
            .iter()
            .map(|(n, _, v)| (adhoc.params[*n], v.clone()))
            .collect();
        self.interp().eval(&adhoc.terms, *item, &bound)
    }

    /// Returns whether ad hoc text `text` parses and checks as one expression.
    pub fn checks(&self, text: &str) -> bool {
        let Ok(items) = parse_adhoc(text, Options::default()).ok() else {
            return false;
        };
        matches!(items.as_slice(), [AdhocItem::Expr(_)])
            && check_adhoc(&self.compiled, &items, &BTreeMap::new()).is_ok()
    }

    /// Run the one statement of ad hoc text `text` over `params`; when it succeeds, its state
    /// becomes the fixture's database.
    pub fn run_with(
        &mut self,
        text: &str,
        params: &[(&str, &str, Value)],
    ) -> Result<Outcome, Abort> {
        let items: Vec<AdhocItem> = parse_adhoc(text, Options::default())
            .ok()
            .unwrap_or_else(|ds| panic!("`{text}` does not parse: {ds:?}"));
        let tys: BTreeMap<String, Ty> = params
            .iter()
            .map(|(n, t, _)| (n.to_string(), self.ty(t)))
            .collect();
        let adhoc = check_adhoc(&self.compiled, &items, &tys)
            .unwrap_or_else(|ds| panic!("`{text}` does not check: {ds:?}"));
        let [item] = adhoc.items.as_slice() else {
            panic!("`{text}` holds one statement")
        };
        let bound: Vec<_> = params
            .iter()
            .map(|(n, _, v)| (adhoc.params[*n], v.clone()))
            .collect();
        let normal = adtb_lang::norm::adhoc(&self.compiled, &adhoc)
            .unwrap_or_else(|e| panic!("`{text}` has no normal form: {e:?}"));
        let normal_bound: Vec<_> = params
            .iter()
            .map(|(n, _, v)| (normal.params()[*n], v.clone()))
            .collect();
        let mut normal_supply = self.supply.clone();
        let normal_out = self.interp().run(
            normal.terms(),
            normal.items()[0],
            &normal_bound,
            &mut normal_supply,
        );
        let mut supply = std::mem::take(&mut self.supply);
        let out = self.interp().run(&adhoc.terms, *item, &bound, &mut supply);
        self.supply = supply;
        assert_eq!(out, normal_out, "`{text}` and its normal form agree");
        if let Ok(o) = &out {
            self.db = o.db.clone();
        }
        out
    }

    /// Run ad hoc text `text` as one transaction: its items in order, with the temp relations
    /// it declares. Returns each item's result. When every item succeeds, the state after the
    /// last, less the rows of its temp relations, becomes the fixture's database; otherwise the
    /// error is the ordinal, from 1, of the item that aborted, every item of the text counted,
    /// and its abort, and nothing is kept.
    pub fn text(&mut self, text: &str) -> Result<Vec<Value>, (usize, Abort)> {
        let items: Vec<AdhocItem> = parse_adhoc(text, Options::default())
            .ok()
            .unwrap_or_else(|ds| panic!("`{text}` does not parse: {ds:?}"));
        let adhoc = check_adhoc(&self.compiled, &items, &BTreeMap::new())
            .unwrap_or_else(|ds| panic!("`{text}` does not check: {ds:?}"));
        let ordinals: Vec<usize> = items
            .iter()
            .enumerate()
            .filter(|(_, i)| {
                matches!(
                    i,
                    AdhocItem::Expr(_) | AdhocItem::Write(_) | AdhocItem::Transact(_)
                )
            })
            .map(|(k, _)| k + 1)
            .collect();
        let schema = adhoc.schema(self.compiled.committed());
        let program = self.compiled.program();
        let normal = adtb_lang::norm::adhoc(&self.compiled, &adhoc)
            .unwrap_or_else(|e| panic!("`{text}` has no normal form: {e:?}"));
        let mut db = self.db.clone();
        let mut normal_db = self.db.clone();
        let mut normal_supply = self.supply.clone();
        let mut out = Vec::new();
        let mut failed = None;
        for (i, (&item, &normal_item)) in adhoc.items.iter().zip(normal.items()).enumerate() {
            let run = |db: &Database, terms, item, supply: &mut Supply| {
                Interpreter::new(schema, program, db)
                    .with_closed(self.closed.clone())
                    .with_files(&self.files)
                    .run(terms, item, &[], supply)
            };
            let got = run(&db, &adhoc.terms, item, &mut self.supply);
            let normal_got = run(&normal_db, normal.terms(), normal_item, &mut normal_supply);
            assert_eq!(
                got,
                normal_got,
                "item {} of `{text}` and its normal form agree",
                i + 1
            );
            match got {
                Ok(o) => {
                    db = o.db;
                    normal_db = normal_got.expect("the normal form agrees").db;
                    out.push(o.result);
                }
                Err(a) => {
                    failed = Some((ordinals[i], a));
                    break;
                }
            }
        }
        if let Some(f) = failed {
            return Err(f);
        }
        let declared = self.schema().relations.len();
        db.retain(|(r, _), _| (r.0 as usize) < declared);
        self.db = db;
        Ok(out)
    }

    pub fn run(&mut self, text: &str) -> Result<Outcome, Abort> {
        self.run_with(text, &[])
    }

    /// Run `text`, which must succeed. Returns its result.
    pub fn ok(&mut self, text: &str) -> Value {
        self.run(text)
            .unwrap_or_else(|a| panic!("`{text}` aborts: {a:?}"))
            .result
    }

    /// Run `text`, which must be rejected. Returns the reason; the database is unchanged.
    pub fn rejected(&mut self, text: &str) -> Rejection {
        let before = self.db.clone();
        match self.run(text) {
            Err(Abort::Reject(r)) => {
                assert_eq!(before, self.db, "a rejected statement changes nothing");
                r
            }
            other => panic!("`{text}` is not rejected: {other:?}"),
        }
    }

    /// Call the registered transaction `decl` with `args`; when it succeeds, its state becomes
    /// the fixture's database.
    pub fn call_txn(&mut self, decl: &str, args: Vec<Value>) -> Result<Outcome, Abort> {
        let items = parse_example(decl, Options::default())
            .ok()
            .unwrap_or_else(|ds| panic!("`{decl}` does not parse: {ds:?}"));
        let [ExampleItem::BundleItem(BundleItem::Txn(t))] = items.as_slice() else {
            panic!("`{decl}` is one transaction")
        };
        let module = self.schema().module_named("app").expect("the module");
        let txn = check_txn(&self.compiled, module, t)
            .unwrap_or_else(|d| panic!("`{decl}` does not check: {}", d.message));
        let normal = adtb_lang::norm::txn(&self.compiled, &txn)
            .unwrap_or_else(|e| panic!("`{decl}` has no normal form: {e:?}"));
        let normal_bound: Vec<_> = if normal.params().len() == args.len() {
            normal
                .params()
                .iter()
                .copied()
                .zip(args.iter().cloned())
                .collect()
        } else {
            normal
                .params()
                .iter()
                .map(|p| (*p, Value::unit()))
                .collect()
        };
        let mut normal_supply = self.supply.clone();
        let normal_out = self.interp().run(
            normal.terms(),
            normal.body(),
            &normal_bound,
            &mut normal_supply,
        );
        let mut supply = std::mem::take(&mut self.supply);
        let out = self
            .interp()
            .run_call(txn.terms(), txn.term(), args, &mut supply);
        self.supply = supply;
        assert_eq!(out, normal_out, "`{decl}` and its normal form agree");
        if let Ok(o) = &out {
            self.db = o.db.clone();
        }
        out
    }

    /// Returns the rows of relation `rel`.
    pub fn table(&self, rel: &str) -> Value {
        let r = self.rel(rel);
        Value::set(
            self.db
                .iter()
                .filter(|((x, _), _)| *x == r)
                .flat_map(|(_, rows)| rows.iter().cloned()),
        )
    }

    pub fn eval(&self, text: &str) -> Result<Value, Abort> {
        self.eval_with(text, &[])
    }

    /// Returns the value of `text`, which must not abort.
    pub fn value(&self, text: &str) -> Value {
        self.eval(text)
            .unwrap_or_else(|a| panic!("`{text}` aborts: {a:?}"))
    }

    /// Call the registered query `decl` with `args`.
    pub fn call_query(&self, decl: &str, args: Vec<Value>) -> Result<Value, Abort> {
        let items = parse_example(decl, Options::default())
            .ok()
            .unwrap_or_else(|ds| panic!("`{decl}` does not parse: {ds:?}"));
        let [ExampleItem::BundleItem(BundleItem::Query(q))] = items.as_slice() else {
            panic!("`{decl}` is one query")
        };
        let module = self.schema().module_named("app").expect("the module");
        let query = check_query(&self.compiled, module, q)
            .unwrap_or_else(|d| panic!("`{decl}` does not check: {}", d.message));
        self.interp().apply(query.terms(), query.term(), args)
    }

    /// Returns the one element of the set `text` denotes.
    pub fn one(&self, text: &str) -> Value {
        let Value::Set(s) = self.value(text) else {
            panic!("`{text}` is not a set")
        };
        assert_eq!(1, s.len(), "`{text}` has one element");
        s.into_iter().next().expect("one element")
    }

    pub fn fault(&self, f: Fault) -> Value {
        self.interp().fault_value(f)
    }
}

pub fn set(vs: impl IntoIterator<Item = Value>) -> Value {
    Value::set(vs)
}

pub fn int(i: i64) -> Value {
    Value::Int(i)
}

pub fn text(t: &str) -> Value {
    Value::text(t)
}

pub fn texts<'a>(ts: impl IntoIterator<Item = &'a str>) -> Value {
    Value::set(ts.into_iter().map(Value::text))
}

pub fn ints(is: impl IntoIterator<Item = i64>) -> Value {
    Value::set(is.into_iter().map(Value::Int))
}

pub fn key(i: i64) -> Value {
    Value::key(Value::Int(i))
}

pub fn keys(is: impl IntoIterator<Item = i64>) -> Value {
    Value::set(is.into_iter().map(key))
}

fn checked(schema: adtb_lang::schema::Schema) -> Compiled {
    let schema = Committed::new(schema).expect("a schema built with nothing ahead commits");
    check_schema(schema).unwrap_or_else(|ds| panic!("the schema does not check: {ds:?}"))
}
