use std::sync::OnceLock;

use super::*;
use crate::capability::Root;
use crate::schema::{self, Said, Tree};

/// A schema object a name of an index element resolves to, as two elements compare it.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Object {
    Type(TypeId),
    Relation(RelId),
    Function(FnId),
    Aggregate(u32),
    Ctor(TypeId, u32),
    Set(RelId, String),
    Field(TypeId, Option<u32>, String),
}

/// Returns the objects name `q` resolves to among `seen`, the names a check resolved, `None`
/// when it resolves to none.
fn object_at(seen: &[(Span, Ref)], q: &ast::QName) -> Option<BTreeSet<Object>> {
    let out: BTreeSet<Object> = seen
        .iter()
        .filter(|(s, _)| *s == q.name.span)
        .filter_map(|(_, r)| match r {
            Ref::Type(d) => Some(Object::Type(*d)),
            Ref::Relation(x) => Some(Object::Relation(*x)),
            Ref::Function(f) => Some(Object::Function(*f)),
            Ref::Aggregate(a) => Some(Object::Aggregate(*a)),
            Ref::Ctor(d, c) => Some(Object::Ctor(*d, *c)),
            Ref::Set(x, n) => Some(Object::Set(*x, n.clone())),
            Ref::Field {
                def, ctor, name, ..
            } => Some(Object::Field(*def, *ctor, name.clone())),
            Ref::BuiltinType | Ref::Anonymous | Ref::Match(_) | Ref::Unresolved => None,
        })
        .collect();
    (!out.is_empty()).then_some(out)
}

/// What holds a unique or an index.
#[derive(Clone, Copy, Debug)]
enum Indexed {
    Relation(RelId),
    /// A stored view, by its function.
    View(FnId),
}

impl Indexed {
    fn relation(self) -> Option<RelId> {
        match self {
            Indexed::Relation(r) => Some(r),
            Indexed::View(_) => None,
        }
    }
}

/// The uniques and indexes of a relation variable or a stored view, with what checking them
/// reads.
struct Owner<'s> {
    of: Indexed,
    name: &'s str,
    module: ModuleId,
    file: FileId,
    /// The type of a row of every constructor.
    row: Ty,
    indexes: &'s [schema::IndexDef],
    /// The name of each constructor of the rows, by index.
    ctors: Vec<&'s str>,
    /// The name of each named set, by position.
    sets: Vec<&'s str>,
}

impl<'s> Owner<'s> {
    /// Returns the owner of relation variable `rel`.
    fn relation(schema: &'s Schema, rel: RelId) -> Self {
        let r = schema.relation(rel);
        let ctors = schema.ty(r.elem_def).ctors();
        Owner {
            of: Indexed::Relation(rel),
            name: &r.name,
            module: r.module,
            file: r.file,
            row: r.elem.clone(),
            indexes: &r.indexes,
            ctors: ctors.iter().map(|c| c.name.as_str()).collect(),
            sets: r.sets.iter().map(|s| s.name.as_str()).collect(),
        }
    }

    /// Returns the owner of stored view `f`, declared in `file`.
    fn view(schema: &'s Schema, f: FnId, file: FileId) -> Self {
        let d = schema.function(f);
        let Ty::Set(row) = &d.result else {
            panic!(
                "stored view `{}` returns a set: building a schema refuses `store` of any other",
                d.name
            );
        };
        let row: &Ty = row;
        let ctors = match row {
            Ty::Data { def, .. } => schema
                .ty(*def)
                .ctors()
                .iter()
                .map(|c| c.name.as_str())
                .collect(),
            _ => Vec::new(),
        };
        Owner {
            of: Indexed::View(f),
            name: &d.name,
            module: d.module,
            file,
            row: row.clone(),
            indexes: d.indexes(),
            ctors,
            sets: Vec::new(),
        }
    }
}

/// Returns the program of every body of `schema`, each function and aggregate checked before
/// the first body that names it, with the diagnostics of the bodies that do not check. With
/// `record`, appends the schema objects each body names. `engine` says what is done with the
/// uniques and indexes of the engine's own relation variables. With `only`, checks the bodies that
/// file declares and what they name, and nothing of the engine's.
pub(crate) fn bodies(
    schema: &Schema,
    record: Option<&mut Vec<FileRef>>,
    judged: Judged,
    engine: EngineIndexes,
    only: Option<FileId>,
) -> (Program, Vec<FileDiag>) {
    let takes = |file: FileId| only.is_none_or(|only| only == file);
    let mut b = Bodies {
        schema,
        only,
        record,
        judged,
        program: Program {
            terms: Terms::default(),
            functions: vec![None; schema.functions.len()],
            constraints: BTreeMap::new(),
            checks: BTreeMap::new(),
            domains: BTreeMap::new(),
            retags: BTreeMap::new(),
            defaults: BTreeMap::new(),
            computed: BTreeMap::new(),
            index_fields: BTreeMap::new(),
            view_index_fields: BTreeMap::new(),
            aggregates: vec![None; schema.aggregates.len()],
            fn_rows: Vec::new(),
            volatile: Volatile::hosted(schema),
        },
        diags: Vec::new(),
        fn_rows: vec![None; schema.functions.len()],
        terms: Terms::default(),
        demand: Rc::default(),
    };
    for (i, _) in schema
        .functions
        .iter()
        .enumerate()
        .filter(|(_, f)| takes(f.file))
    {
        b.demand(Demanded::Function(FnId(i as u32)));
    }
    for (i, _) in schema
        .aggregates
        .iter()
        .enumerate()
        .filter(|(_, a)| takes(a.file))
    {
        b.demand(Demanded::Aggregate(i as u32));
    }
    b.constraints();
    b.checks();
    b.domains();
    if engine == EngineIndexes::Charged && only.is_none() {
        b.charge_engine_indexes();
    }
    for (i, r) in schema
        .relations
        .iter()
        .enumerate()
        .filter(|(_, r)| takes(r.file))
    {
        b.relation(RelId(i as u32), r);
        if engine == EngineIndexes::Checked || !r.file.is_engine() {
            b.indexes(&Owner::relation(schema, RelId(i as u32)));
        }
    }
    for (i, f) in schema.functions.iter().enumerate() {
        if let Some((file, _)) = f.stored.as_ref().filter(|(file, _)| takes(*file)) {
            b.indexes(&Owner::view(schema, FnId(i as u32), *file));
        }
    }
    b.finish()
}

pub(super) struct Bodies<'s, 'r> {
    schema: &'s Schema,
    /// The file whose bodies are walked, every one when `None`.
    only: Option<FileId>,
    record: Option<&'r mut Vec<FileRef>>,
    judged: Judged,
    program: Program,
    diags: Vec<FileDiag>,
    fn_rows: Vec<Option<RelId>>,
    terms: Terms,
    demand: Rc<Demand>,
}

/// A function or an aggregate, whose body the checker checks before a body that names it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Demanded {
    Function(FnId),
    Aggregate(u32),
}

/// Which functions and aggregates of a schema are checked, and what the body being checked names.
#[derive(Debug, Default)]
pub(super) struct Demand {
    /// Each function and aggregate whose check began, `true` once it ended.
    started: RefCell<BTreeMap<Demanded, bool>>,
    /// What the body being checked names that no check began on.
    pending: RefCell<BTreeSet<Demanded>>,
    /// Each function and aggregate a body named while its own check was under way.
    cycles: RefCell<BTreeSet<Demanded>>,
}

impl Demand {
    /// Record that the body being checked names `d`.
    pub(super) fn named(&self, d: Demanded) {
        match self.started.borrow().get(&d) {
            None => {
                self.pending.borrow_mut().insert(d);
            }
            Some(false) => {
                self.cycles.borrow_mut().insert(d);
            }
            Some(true) => {}
        }
    }
}

impl<'s> Bodies<'s, '_> {
    pub(super) fn schema(&self) -> &'s Schema {
        self.schema
    }

    /// Returns whether the bodies file `file` declares are walked.
    pub(super) fn takes(&self, file: FileId) -> bool {
        self.only.is_none_or(|only| only == file)
    }

    pub(super) fn refuse(&mut self, d: FileDiag) {
        self.diags.push(d);
    }

    /// Returns what `f` gives checking a body of `module` in `file`, checking first each function
    /// and aggregate it names that is not checked; `None` with its diagnostic when it fails.
    pub(super) fn run<T>(
        &mut self,
        module: ModuleId,
        ctx: Context,
        file: FileId,
        f: &mut dyn FnMut(&mut Checker) -> R<T>,
    ) -> Option<T> {
        loop {
            let mut c = Checker::with_rows(
                self.schema,
                Visible::module(module),
                ctx,
                self.fn_rows.clone(),
            );
            c.volatile = self.program.volatile.clone();
            c.demand = Some(Rc::clone(&self.demand));
            c.terms = std::mem::take(&mut self.terms);
            if self.record.is_some() {
                c.coverage = false;
            }
            let r = f(&mut c);
            self.terms = std::mem::take(&mut c.terms);
            let pending = std::mem::take(&mut *self.demand.pending.borrow_mut());
            if pending.is_empty() {
                return self.ran(c, file, r);
            }
            for d in pending {
                self.demand(d);
            }
        }
    }

    fn ran<T>(&mut self, c: Checker, file: FileId, r: R<T>) -> Option<T> {
        if let Some(out) = self.record.as_deref_mut() {
            out.extend(c.refs.take_in(file));
        }
        // A charge that ran out without failing its step fails the body here.
        let spent = limit::charge(Pass::Check, 0);
        match r.and_then(|t| spent.map(|()| t).map_err(|s| s.at(Span::default()))) {
            Ok(t) => Some(t),
            Err(d) => {
                self.diags.push(FileDiag { file, diag: d });
                None
            }
        }
    }

    /// Check the body of `d` unless its check began.
    fn demand(&mut self, d: Demanded) {
        if self.demand.started.borrow().contains_key(&d) {
            return;
        }
        self.demand.started.borrow_mut().insert(d, false);
        match d {
            Demanded::Function(id) => self.function(id),
            Demanded::Aggregate(i) => self.aggregate(i as usize),
        }
        self.demand.started.borrow_mut().insert(d, true);
    }

    fn function(&mut self, id: FnId) {
        let def = self.schema.function(id);
        let ast::FnBody::Expr(body) = &def.body else {
            return;
        };
        let mut rows = None;
        let tm = self.run(def.module, Context::Schema, def.file, &mut |c| {
            let (tm, r) = c.function(def, body)?;
            rows = r;
            Ok(tm)
        });
        self.fn_rows[id.0 as usize] = rows;
        self.program.functions[id.0 as usize] = tm;
        self.calls(Root::Function(id), tm);
    }

    fn aggregate(&mut self, i: usize) {
        let def = &self.schema.aggregates[i];
        let mut parts = None;
        self.run(def.module, Context::Schema, def.file, &mut |c| {
            let p = c.aggregate_decl(def)?;
            parts = Some(p);
            Ok(p.init)
        });
        let terms = (parts.iter()).flat_map(|p| [p.init, p.step, p.merge, p.finish]);
        terms.for_each(|t| self.calls(Root::Aggregate(i), Some(t)));
        self.program.aggregates[i] = parts;
    }

    /// Note whether `t`, of the body of `root`, calls a volatile function.
    fn calls(&mut self, root: Root, t: Option<Tm>) {
        let volatile = &mut self.program.volatile;
        if t.is_some_and(|t| volatile.called(self.schema, &self.terms, t, Pass::Check)) {
            volatile.insert(root);
        }
    }

    /// Returns the refusal of each function and aggregate a body named while its own check was
    /// under way.
    fn recursion(&self) -> Vec<FileDiag> {
        let schema = self.schema;
        let refused = |kind: &str, name: &str, file: FileId, span: Span| FileDiag {
            file,
            diag: diag(
                span,
                format!("{kind} `{name}` calls itself; recursion is written with `fix`"),
            ),
        };
        self.demand
            .cycles
            .borrow()
            .iter()
            .map(|&d| match d {
                Demanded::Function(id) => {
                    let f = schema.function(id);
                    refused("function", &f.name, f.file, f.span)
                }
                Demanded::Aggregate(i) => {
                    let a = &schema.aggregates[i as usize];
                    refused("aggregate", &a.name, a.file, a.decl.name.span)
                }
            })
            .collect()
    }

    fn constraints(&mut self) {
        let schema = self.schema;
        for (i, con) in schema.constraint_defs() {
            if !self.takes(con.file) {
                continue;
            }
            if let Some(tm) = self.run(con.module, Context::Schema, con.file, &mut |c| {
                c.constraint(&con.query)
            }) {
                self.program.constraints.insert(i, tm);
            }
        }
    }

    fn checks(&mut self) {
        let schema = self.schema;
        for (i, chk) in schema.check_defs() {
            if !self.takes(chk.file) {
                continue;
            }
            if let Some(tm) = self.run(chk.module, Context::Schema, chk.file, &mut |c| {
                c.check_clause(chk.relation, chk.scope.named().cloned(), &chk.predicate)
            }) {
                self.program.checks.insert(i, tm);
            }
        }
    }

    fn domains(&mut self) {
        let schema = self.schema;
        for (i, t) in schema.types.iter().enumerate() {
            if let TypeDefKind::Newtype {
                base,
                domain: Some(d),
            } = &t.kind
                && self.takes(t.file)
            {
                let mut var = None;
                if let Some(tm) = self.run(t.module, Context::Schema, t.file, &mut |c| {
                    c.scope.push();
                    let v = c.bind("self", base.clone(), None, Provenance::Built);
                    var = Some(v);
                    let ty = c.bool_ty();
                    let out = c.check(d, &ty)?;
                    Ok(out.tm)
                }) {
                    self.program
                        .domains
                        .insert(TypeId(i as u32), (var.expect("bound"), tm));
                }
            }
        }
    }

    fn relation(&mut self, rel: RelId, r: &schema::RelationDef) {
        let mut checked: Vec<(Span, Ty, Option<Tm>)> = Vec::new();
        for (j, d) in r.defaults.iter().enumerate() {
            let DefaultValue::Expr(e) = &d.value else {
                continue;
            };
            let fty = self.schema.ty(r.elem_def).field_def(d.field).ty.clone();
            let tm = match checked
                .iter()
                .find(|(s, t, _)| *s == d.written && *t == fty)
            {
                Some(&(.., tm)) => tm,
                None => {
                    let tm = self.run(r.module, Context::Schema, r.file, &mut |c| {
                        c.default_clause(rel, d.field, e)
                    });
                    checked.push((d.written, fty, tm));
                    tm
                }
            };
            if let Some(tm) = tm {
                self.program.defaults.insert((rel, j), tm);
            }
        }
        for (j, comp) in r.computed.iter().enumerate() {
            let mut var = None;
            if let Some(tm) = self.run(r.module, Context::Schema, r.file, &mut |c| {
                c.scope.push();
                var = Some(c.bind("self", r.elem.clone(), Some(rel), Provenance::Snapshot));
                Ok(c.check(&comp.expr, &comp.ty)?.tm)
            }) {
                self.program
                    .computed
                    .insert((rel, j), (var.expect("bound"), tm));
            }
        }
    }

    /// Charge what checking the uniques and indexes of the engine's own relation variables does,
    /// which is the same in every schema, counted over the first schema of the process.
    ///
    /// Preconditions:
    /// - Every function and aggregate is checked.
    fn charge_engine_indexes(&mut self) {
        static CHARGED: OnceLock<usize> = OnceLock::new();
        let charged = *CHARGED.get_or_init(|| {
            limit::charged_by(|| {
                let named = self.record.as_ref().map(|record| record.len());
                for (i, r) in self.schema.relations.iter().enumerate() {
                    if r.file.is_engine() {
                        self.indexes(&Owner::relation(self.schema, RelId(i as u32)));
                    }
                }
                if let Some((record, named)) = self.record.as_deref_mut().zip(named) {
                    record.truncate(named);
                }
                self.program.index_fields.clear();
            })
        });
        // A body checked after this meets the refusal at its next charge.
        limit::charge(Pass::Check, charged).ok();
    }

    /// Check each element of each unique and index of `o`, and refuse a unique or index that is
    /// one with an earlier one where this check judges it.
    fn indexes(&mut self, o: &Owner) {
        let mut trees = Vec::new();
        for (j, ix) in o.indexes.iter().enumerate() {
            let mut elems = Some(Vec::new());
            for (k, e) in ix.fields.iter().enumerate() {
                let mut path = Vec::new();
                let mut seen = Vec::new();
                if let Some(value) = self.run(o.module, Context::Schema, o.file, &mut |c| {
                    let (f, ty) = c.index_field(&o.row, o.of.relation(), ix.scope.clone(), e)?;
                    c.keyable(o.name, ix, k, &ty)?;
                    path = f.path;
                    seen = c.refs.seen();
                    Ok(f.value)
                }) {
                    let field = IndexField { value, path };
                    match o.of {
                        Indexed::Relation(rel) => self.program.index_fields.insert(
                            IndexFieldAt {
                                of: rel,
                                index: j,
                                field: k,
                            },
                            field,
                        ),
                        Indexed::View(f) => self.program.view_index_fields.insert(
                            IndexFieldAt {
                                of: f,
                                index: j,
                                field: k,
                            },
                            field,
                        ),
                    };
                }
                let tree = schema::tree(e, &mut |q| object_at(&seen, q));
                elems = elems.zip(tree).map(|(mut ts, t)| {
                    ts.push(t);
                    ts
                });
            }
            trees.push(elems);
        }
        if matches!(o.of, Indexed::View(_)) || self.judged == Judged::Here {
            self.indexes_once(o, &trees);
        }
    }

    /// Refuse each unique or index of `o` that is one with an earlier one, as
    /// `schema::same_unique` and `schema::same_index` decide over `trees`, its elements' trees, an
    /// index with an element that does not check being one with none.
    fn indexes_once(&mut self, o: &Owner, trees: &[Option<Vec<Tree<BTreeSet<Object>>>>]) {
        let every = || (0..o.ctors.len() as u32).collect();
        let reach = |ix: &schema::IndexDef| -> BTreeSet<u32> {
            ix.scope
                .clone()
                .map_or_else(every, |cs| cs.into_iter().collect())
        };
        let written = |ix: &schema::IndexDef| ix.written().map(|w| w.iter().copied().collect());
        let eq = |a: &BTreeSet<Object>, b: &BTreeSet<Object>| a == b;
        for (i, (x, xt)) in o.indexes.iter().zip(trees).enumerate() {
            let Some(xt) = xt else { continue };
            let held = o.indexes[..i].iter().zip(trees).position(|(y, yt)| {
                let Some(yt) = yt else { return false };
                match (x.unique == Uniqueness::Plain, y.unique == Uniqueness::Plain) {
                    (false, false) => schema::same_unique(
                        &schema::UniqueShape {
                            reach: &reach(x),
                            trees: xt,
                        },
                        &schema::UniqueShape {
                            reach: &reach(y),
                            trees: yt,
                        },
                        &eq,
                    ),
                    (true, true) => {
                        let (xw, yw): (Option<BTreeSet<_>>, Option<BTreeSet<_>>) =
                            (written(x), written(y));
                        schema::same_index(
                            &schema::IndexShape {
                                interval: x.interval,
                                written: xw.as_ref(),
                                trees: xt,
                            },
                            &schema::IndexShape {
                                interval: y.interval,
                                written: yw.as_ref(),
                                trees: yt,
                            },
                            &eq,
                        )
                    }
                    _ => false,
                }
            });
            let Some(j) = held else { continue };
            let why = schema::one_refusal(
                Said::Declaration,
                o.name,
                &o.indexes[j].shown(&o.ctors, &o.sets),
                &x.shown(&o.ctors, &o.sets),
            );
            let span = x.fields.first().map_or(Span::default(), |f| f.span);
            self.refuse(FileDiag {
                file: o.file,
                diag: Diag::new(span, why),
            });
        }
    }

    fn finish(mut self) -> (Program, Vec<FileDiag>) {
        let mut diags = self.recursion();
        diags.append(&mut self.diags);
        if let Some(at) = diags.iter().position(|d| d.diag.kind == DiagKind::Spent) {
            diags.truncate(at + 1);
        }
        self.diags = diags;
        self.program.retags = write::delete_actions(&mut self);
        self.program.terms = self.terms;
        self.program.fn_rows = self.fn_rows;
        (self.program, self.diags)
    }
}
