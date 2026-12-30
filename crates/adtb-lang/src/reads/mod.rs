//! What a checked term reads by inspection as written, through the schema functions it calls.

#![deny(
    clippy::wildcard_enum_match_arm,
    clippy::match_wildcard_for_single_variants
)]

use std::collections::{BTreeMap, BTreeSet};

use crate::check::{AggregateTerms, AsSchema, Compiled, Source};
use crate::kernel::{Agg, CaseArm, Kind, Prim, Search, Terms, Tm, Var};
use crate::limit::{self, Pass, Spent};
use crate::schema::{FieldRef, Schema, ctor};
use crate::types::{CtorSet, FnId, RelId, RelRef, Ty, TypeId};

mod origin;

pub use origin::KeySource;
use origin::{Context, Flow, Flows};

/// A field of the rows of a constructor of a relation.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Charge {
    pub rel: RelId,
    pub ctor: u32,
    pub field: FieldRef,
}

/// What some checked terms read by inspection.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ReadSet {
    ranged: BTreeMap<RelId, CtorSet>,
    whole: BTreeSet<RelId>,
    references: BTreeMap<(RelId, Option<CtorSet>), BTreeSet<KeySource>>,
    rows: BTreeSet<TypeId>,
    fields: BTreeMap<FieldRef, Uses>,
    charged: BTreeMap<Charge, Uses>,
    reached: BTreeSet<RelId>,
    /// Each field read of rows whose relation no rule finds, until it is charged to every
    /// relation of its type the terms reach.
    unknown: BTreeMap<FieldRef, Uses>,
}

impl ReadSet {
    /// Returns the relations ranged over, or kept whole by an upsert, each with the constructors
    /// ranged over, in order.
    pub fn ranged(&self) -> &BTreeMap<RelId, CtorSet> {
        &self.ranged
    }

    /// Returns the relations one term ranges over by the relation's own name, or an upsert keeps
    /// whole.
    pub fn whole(&self) -> &BTreeSet<RelId> {
        &self.whole
    }

    /// Returns the relations followed by reference, each with the constructors its reference
    /// admits, `None` for a reference to the relation itself, and where the keys followed were
    /// read from, never nowhere.
    pub fn references(&self) -> &BTreeMap<(RelId, Option<CtorSet>), BTreeSet<KeySource>> {
        &self.references
    }

    /// Returns each declared type a value returned or compared whole holds at any depth of its
    /// type, counted where the value is used, not where a term builds it from others.
    pub fn rows(&self) -> &BTreeSet<TypeId> {
        &self.rows
    }

    /// Returns each field read, with how its value is used.
    pub fn fields(&self) -> &BTreeMap<FieldRef, Uses> {
        &self.fields
    }

    /// Returns each field read of the rows of each constructor of each relation they were read
    /// from, with how its value is used.
    pub fn charged(&self) -> &BTreeMap<Charge, Uses> {
        &self.charged
    }

    /// Returns the relations whose rows are reached at all.
    pub fn reached(&self) -> &BTreeSet<RelId> {
        &self.reached
    }

    /// Add every read of `other`.
    pub fn union(&mut self, other: ReadSet) {
        for (r, cs) in other.ranged {
            self.range(r, cs);
        }
        self.whole.extend(other.whole);
        for (r, from) in other.references {
            self.references.entry(r).or_default().extend(from);
        }
        self.rows.extend(other.rows);
        for (f, u) in other.fields {
            self.fields.entry(f).or_default().union(u);
        }
        for (c, u) in other.charged {
            self.charged.entry(c).or_default().union(u);
        }
        self.reached.extend(other.reached);
        for (f, u) in other.unknown {
            self.unknown.entry(f).or_default().union(u);
        }
    }

    fn range(&mut self, r: RelId, cs: impl IntoIterator<Item = u32>) {
        let at = self.ranged.entry(r).or_default();
        at.extend(cs);
        at.sort_unstable();
        at.dedup();
    }
}

/// How a term uses the value of a field it reads.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Uses {
    value: bool,
    decides: bool,
    distinguishes: bool,
}

impl Uses {
    /// Returns whether the field's value is used other than to choose between outcomes.
    pub fn value(self) -> bool {
        self.value
    }

    /// Returns whether the field's value chooses between outcomes: it is matched, tested against
    /// a literal, or read by the condition of an `if`.
    pub fn decides(self) -> bool {
        self.decides
    }

    /// Returns whether a choice the field's value makes can go more than one way: a match whose
    /// arms do not all have one body, a literal test or an `if` condition.
    pub fn distinguishes(self) -> bool {
        self.distinguishes
    }

    fn union(&mut self, other: Uses) {
        self.value |= other.value;
        self.decides |= other.decides;
        self.distinguishes |= other.distinguishes;
    }

    fn add(&mut self, used: Use) {
        match used {
            Use::Unused | Use::Evaluated => {}
            Use::Value => self.value = true,
            Use::Decides { distinguishes } => {
                self.decides = true;
                self.distinguishes |= distinguishes;
            }
        }
    }
}

/// How a term's value is used: never evaluated, evaluated and dropped, as it becomes or affects
/// the result, or to choose between outcomes. An unused term reaches the relations it ranges over
/// and reads nothing; a field accessed as a dropped value is held with no use set.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Use {
    Unused,
    Evaluated,
    Value,
    Decides { distinguishes: bool },
}

/// Whether a term's value is inspected whole: not, only by the keys of the stored rows it is, as
/// a merge of rows of one relation in one state compares them, or wholly.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Whole {
    No,
    Key,
    Yes,
}

/// A term reached by occurrence: whether its value is used whole, how it is used, and whether it
/// lies within a field of a constructor or record a term builds whose value decides nothing.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct Occurrence {
    t: Tm,
    whole: Whole,
    used: Use,
    built: bool,
}

/// A body a term reaches.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Callee {
    Function(FnId),
    /// A user-defined aggregate, by position among the schema's aggregates.
    Aggregate(u32),
}

/// How an occurrence is used: whether whole, how, and whether within a field of a product a term
/// builds whose value decides nothing.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct How {
    whole: Whole,
    used: Use,
    built: bool,
}

impl Occurrence {
    fn at(t: Tm, how: How) -> Occurrence {
        Occurrence {
            t,
            whole: how.whole,
            used: how.used,
            built: how.built,
        }
    }

    fn how(self) -> How {
        How {
            whole: self.whole,
            used: self.used,
            built: self.built,
        }
    }
}

/// Where a field read reads: rows of a constructor of a relation, rows of any relation of its
/// type the terms reach, or no stored row.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Seat {
    Row(RelId, u32),
    Unknown,
    Unstored,
}

/// Returns what `src` reads by inspection, through the functions and user-defined aggregates of
/// the program of `compiled` it calls.
///
/// Preconditions:
/// - `src` is checked against `compiled`.
/// - Every user aggregate the program declares has its init, step, merge and finish checked.
///
/// Charge each occurrence judged, its bodies' included, to the spend of the text being compiled,
/// failing past it.
pub fn of(compiled: &Compiled<impl AsSchema>, src: Source<'_>) -> Result<ReadSet, Spent> {
    read(compiled, src, true)
}

/// Returns what [`of`] does of a body a database holds, which charges no text.
pub fn stored(compiled: &Compiled<impl AsSchema>, src: Source<'_>) -> Result<ReadSet, Spent> {
    limit::uncharged(|| of(compiled, src))
}

/// Returns what [`of`] does, leaving out what the body of each read of the past reads.
pub fn present(compiled: &Compiled<impl AsSchema>, src: Source<'_>) -> Result<ReadSet, Spent> {
    read(compiled, src, false)
}

fn read(compiled: &Compiled<impl AsSchema>, src: Source<'_>, past: bool) -> Result<ReadSet, Spent> {
    let mut reads = ReadSet::default();
    let schema = compiled.schema();
    let mut bodies = Bodies {
        schema,
        program: compiled.program(),
        judged: BTreeMap::new(),
        flows: BTreeMap::new(),
        past,
    };
    reads.occurrences(
        &mut bodies,
        src.terms(),
        [(
            src.root(),
            How {
                whole: Whole::Yes,
                used: Use::Value,
                built: false,
            },
        )],
        &Context::query(),
    );
    limit::charge(Pass::Reads, 0)?;
    for (f, u) in std::mem::take(&mut reads.unknown) {
        for &r in &reads.reached {
            let def = schema.relation(r).elem_def;
            if def != f.def() {
                continue;
            }
            for c in ctors(schema, r) {
                if f.ctor().is_none_or(|k| k == c) {
                    reads
                        .charged
                        .entry(Charge {
                            rel: r,
                            ctor: c,
                            field: f,
                        })
                        .or_default()
                        .union(u);
                }
            }
        }
    }
    Ok(reads)
}

/// The uses of each parameter of a body, by position, or of every parameter of a user aggregate's
/// parts, as one.
type Params = Vec<BTreeSet<How>>;

/// A body with its root used one way in one context.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct Judging {
    callee: Callee,
    how: How,
    ctx: Context,
}

/// The bodies a read set follows, with how each one judged with its root used one way in one
/// context uses each of its parameters, `None` while it is being judged, and what each function
/// called in one context returns, `None` while it is being judged.
struct Bodies<'p> {
    schema: &'p Schema,
    program: &'p crate::check::Program,
    judged: BTreeMap<Judging, Option<Params>>,
    flows: BTreeMap<(FnId, Context), Option<Flow>>,
    /// Whether the body of a read of the past is read.
    past: bool,
}

/// The terms of one body, what the rows of each hold, and the fields each variable bound to a
/// field, or to the value matched of one, holds.
struct Arena<'t> {
    terms: &'t Terms,
    flows: Flows<'t>,
    aliases: BTreeMap<Var, BTreeSet<(FieldRef, Seat)>>,
}

impl ReadSet {
    /// Record the reads of the body `callee`, its root used as `how` and its parameters holding
    /// what `ctx` gives, once, and return how it uses each of its parameters: a function's by
    /// position, a user aggregate's deciding uses as one. Returns `None` for a body being judged
    /// and for a function with no body.
    fn callee(
        &mut self,
        bodies: &mut Bodies,
        callee: Callee,
        how: How,
        ctx: Context,
    ) -> Option<Params> {
        let key = Judging { callee, how, ctx };
        if let Some(d) = bodies.judged.get(&key) {
            return d.clone();
        }
        bodies.judged.insert(key.clone(), None);
        let program = bodies.program;
        let out = match callee {
            Callee::Function(f) => {
                let body = program.function_source(f)?;
                let uses = self.occurrences(bodies, body.terms(), [(body.root(), how)], &key.ctx);
                parameters(body.terms(), body.root())
                    .iter()
                    .map(|p| uses.get(p).cloned().unwrap_or_default())
                    .collect()
            }
            Callee::Aggregate(a) => {
                let AggregateTerms {
                    init,
                    step,
                    merge,
                    finish,
                } = program
                    .aggregates()
                    .get(a as usize)
                    .copied()
                    .flatten()
                    .unwrap_or_else(|| {
                        panic!("a checked program holds the parts of aggregate {a}")
                    });
                let roots = [init, step, merge, finish].map(|r| (r, how));
                let uses = self.occurrences(bodies, program.terms(), roots, &key.ctx);
                let every: BTreeSet<How> = [step, merge, finish]
                    .into_iter()
                    .flat_map(|p| parameters(program.terms(), p))
                    .flat_map(|p| uses.get(&p).cloned().unwrap_or_default())
                    .filter(|how| matches!(how.used, Use::Decides { .. }))
                    .map(|how| How {
                        built: false,
                        ..how
                    })
                    .collect();
                vec![every]
            }
        };
        bodies.judged.insert(key, Some(out.clone()));
        Some(out)
    }

    /// Record the reads of every term under `roots`, each root used as given, in `ctx`; the value
    /// a `let` binds, evaluated, and, unless it is an alias, again at each occurrence of its
    /// variable as that occurrence is used; each argument of a call, evaluated, and again as the
    /// body, its root used as the call is outside any product, uses its parameter, or, with no
    /// body judged, whole as the call is and deciding whole; and the argument of an application
    /// of a function value again as deciding whole.
    /// Returns how each variable is used where it occurs.
    fn occurrences(
        &mut self,
        bodies: &mut Bodies,
        terms: &Terms,
        roots: impl IntoIterator<Item = (Tm, How)>,
        ctx: &Context,
    ) -> BTreeMap<Var, BTreeSet<How>> {
        let roots: Vec<(Tm, How)> = roots.into_iter().collect();
        let tms: Vec<Tm> = roots.iter().map(|&(t, _)| t).collect();
        let mut arena = Arena {
            terms,
            flows: Flows::new(terms, &tms, ctx),
            aliases: BTreeMap::new(),
        };
        let mut seen = BTreeSet::new();
        let mut lets = BTreeMap::new();
        let mut uses: BTreeMap<Var, BTreeSet<How>> = BTreeMap::new();
        let mut renames: BTreeMap<Var, Var> = BTreeMap::new();
        let mut stack: Vec<Occurrence> = roots
            .into_iter()
            .map(|(t, how)| Occurrence::at(t, how))
            .collect();
        while let Some(o) = stack.pop() {
            if seen.insert(o) {
                if limit::charge(Pass::Reads, 1).is_err() {
                    break;
                }
                let live = o.used != Use::Unused;
                if o.whole != Whole::No && live && !forwards(terms.kind(o.t)) {
                    self.used_whole(bodies, &mut arena, o);
                }
                self.reads_of(bodies, &mut arena, o);
                if let Kind::Let(v, e, _) = terms.kind(o.t)
                    && !binds_alias(terms, *e)
                {
                    lets.insert(*v, *e);
                }
                renamed(terms, o.t, &mut renames);
                if let Kind::Var(v) = terms.kind(o.t) {
                    if let Some(&e) = lets.get(v) {
                        stack.push(Occurrence { t: e, ..o });
                    }
                    let mut v = Some(*v);
                    while let Some(x) = v
                        && live
                        && uses.entry(x).or_default().insert(o.how())
                    {
                        v = renames.get(&x).copied();
                    }
                }
                stack.extend(self.passed(bodies, &mut arena, o));
                if live {
                    stack.extend(operands(bodies, &mut arena, o));
                } else {
                    let unused = How {
                        whole: Whole::No,
                        used: Use::Unused,
                        built: false,
                    };
                    stack.extend(
                        terms
                            .children(o.t)
                            .into_iter()
                            .map(|c| Occurrence::at(c, unused)),
                    );
                }
            }
        }
        uses
    }

    /// Returns the occurrences `o` passes to a body: the argument of an application of a function
    /// value as deciding whole; each argument of a call as the body uses its parameter, or, with
    /// no body judged, whole as the call is and deciding whole; and the body of a user aggregate
    /// as its parts use their parameters, or deciding whole.
    fn passed(&mut self, bodies: &mut Bodies, arena: &mut Arena, o: Occurrence) -> Vec<Occurrence> {
        let terms = arena.terms;
        let live = o.used != Use::Unused;
        let any = How {
            whole: Whole::Yes,
            used: Use::Decides {
                distinguishes: true,
            },
            built: false,
        };
        let mut passed: Vec<(Tm, BTreeSet<How>)> = Vec::new();
        if let Kind::App(_, a) = terms.kind(o.t)
            && live
        {
            passed.push((*a, BTreeSet::from([any])));
        }
        if let Kind::Call { func, args, .. } = terms.kind(o.t) {
            let root = How {
                whole: o.whole,
                used: o.used,
                built: false,
            };
            let flows = args.iter().map(|&a| arena.flows.flow(bodies, a)).collect();
            let ctx = Context::call(flows, arena.flows.at(o.t));
            match self.callee(bodies, Callee::Function(*func), root, ctx) {
                Some(params) if params.len() == args.len() => {
                    passed.extend(args.iter().copied().zip(params));
                }
                _ if live => passed.extend(args.iter().map(|&a| {
                    (
                        a,
                        BTreeSet::from([
                            How {
                                whole: Whole::Yes,
                                ..o.how()
                            },
                            any,
                        ]),
                    )
                })),
                _ => {}
            }
        }
        if let Kind::Agg {
            op: Agg::User(a),
            body,
            ..
        } = terms.kind(o.t)
        {
            let parts = How {
                whole: Whole::Yes,
                used: if live { Use::Value } else { Use::Unused },
                built: false,
            };
            let ctx = Context::aggregate(arena.flows.at(o.t));
            match self.callee(bodies, Callee::Aggregate(*a), parts, ctx) {
                Some(every) => passed.extend(every.into_iter().map(|d| (*body, d))),
                None if live => passed.push((*body, BTreeSet::from([any]))),
                None => {}
            }
        }
        passed
            .into_iter()
            .flat_map(|(t, hows)| hows.into_iter().map(move |how| Occurrence::at(t, how)))
            .collect()
    }

    /// Record that the value of `o`, a term that does not build its value from its operands', is
    /// used whole as `o` says: with `Whole::Yes`, each declared type its type holds, when it
    /// decides each field of those types, and every field of each stored row it holds; with
    /// `Whole::Key`, the key of each stored row it holds.
    fn used_whole(&mut self, bodies: &mut Bodies, arena: &mut Arena, o: Occurrence) {
        let schema = bodies.schema;
        let ty = arena.terms.ty(o.t);
        let flow = arena.flows.flow(bodies, o.t);
        let mut defs = BTreeSet::new();
        rows_in(ty, &mut defs);
        let keyed = |r: RelId, f: FieldRef| {
            o.whole == Whole::Yes
                || schema
                    .relation(r)
                    .key
                    .contains(&schema.ty(f.def()).field_def(f).name)
        };
        for &origin in flow.origins() {
            let (r, c) = (origin.rel(), origin.ctor());
            let def = schema.relation(r).elem_def;
            for (f, _) in schema.ty(def).field_refs() {
                if f.ctor().is_none_or(|k| k == c) && keyed(r, f) {
                    self.charge(f, Seat::Row(r, c), o.used);
                }
            }
        }
        if flow.is_unknown() {
            for (i, rel) in schema.relations.iter().enumerate() {
                let r = RelId(u32::try_from(i).expect("fewer than 2^32 relations"));
                if defs.contains(&rel.elem_def) {
                    for (f, _) in schema.ty(rel.elem_def).field_refs() {
                        if keyed(r, f) {
                            self.charge(f, Seat::Unknown, o.used);
                        }
                    }
                }
            }
        }
        if o.whole == Whole::Yes {
            if matches!(o.used, Use::Decides { .. }) {
                for &d in &defs {
                    for (f, _) in schema.ty(d).field_refs() {
                        self.fields.entry(f).or_default().add(o.used);
                    }
                }
            }
            self.rows.extend(defs);
        }
    }

    /// Record that field `f` is read where `seat` says, its value used as `used`.
    fn charge(&mut self, f: FieldRef, seat: Seat, used: Use) {
        self.fields.entry(f).or_default().add(used);
        match seat {
            Seat::Row(r, c) => self
                .charged
                .entry(Charge {
                    rel: r,
                    ctor: c,
                    field: f,
                })
                .or_default()
                .add(used),
            Seat::Unknown => self.unknown.entry(f).or_default().add(used),
            Seat::Unstored => {}
        }
    }

    /// Record the reads the occurrence `o` makes itself. A variable `o` binds to a field, or to
    /// the value matched of one, joins the aliases of `arena` with the fields it holds.
    ///
    /// Preconditions: a variable's binder is visited before its occurrences.
    fn reads_of(&mut self, bodies: &mut Bodies, arena: &mut Arena, o: Occurrence) {
        let (schema, terms, t, used) = (bodies.schema, arena.terms, o.t, o.used);
        match terms.kind(t) {
            Kind::Rel(r, set) | Kind::Transition(_, r, set) => {
                self.reached.insert(*r);
                let cs = schema.selected(schema.relation(*r).elem_def, set);
                if used != Use::Unused {
                    let key = &schema.relation(*r).key;
                    let def = schema.relation(*r).elem_def;
                    for (f, d) in schema.ty(def).field_refs() {
                        for &c in &cs {
                            if key.contains(&d.name) && f.ctor().is_none_or(|k| k == c) {
                                self.charge(f, Seat::Row(*r, c), Use::Value);
                            }
                        }
                    }
                }
                if set.is_none() {
                    self.whole.insert(*r);
                }
                self.range(*r, cs);
            }
            Kind::Deref { key, admits, .. } => {
                if let Ty::Key { rel, .. } = terms.ty(*key) {
                    match declared(schema, *rel) {
                        Some(rel) => {
                            self.reached.insert(rel);
                            let mut from = arena.flows.flow(bodies, *key).keys().clone();
                            if from.is_empty() {
                                from.insert(KeySource::Unknown);
                            }
                            (self.references.entry((rel, admits.clone())).or_default())
                                .extend(from);
                        }
                        None if used != Use::Unused => rows_in(terms.ty(t), &mut self.rows),
                        None => {}
                    }
                }
            }
            Kind::Field(x, name)
                if used != Use::Unused && (!terms.is_transport(t) || o.whole == Whole::Yes) =>
            {
                for (f, seat) in read_at(bodies, arena, *x, name) {
                    self.charge(f, seat, used);
                }
            }
            Kind::Var(v) if used != Use::Unused => {
                for &(f, seat) in arena.aliases.get(v).into_iter().flatten() {
                    self.charge(f, seat, used);
                }
            }
            Kind::Case { scrutinee, arms } => {
                let held = held_fields(bodies, arena, *scrutinee);
                if !held.is_empty() {
                    for &CaseArm { var: v, .. } in arms {
                        arena.aliases.insert(v, held.clone());
                    }
                }
            }
            Kind::Let(v, e, _) => {
                let held = held_fields(bodies, arena, *e);
                if !held.is_empty() {
                    arena.aliases.insert(*v, held);
                }
            }
            Kind::Upsert {
                rel: r,
                old,
                otherwise,
                ..
            } => {
                self.reached.insert(*r);
                if names_row(terms, *otherwise, *old) {
                    self.whole.insert(*r);
                    self.range(*r, ctors(schema, *r));
                }
            }
            Kind::LetBang(v, write, body) => {
                if let Some(r) = keeping_upsert(terms, *write)
                    && names_row(terms, *body, *v)
                {
                    self.whole.insert(r);
                    self.range(r, ctors(schema, r));
                }
            }
            Kind::Const(..)
            | Kind::Var(..)
            | Kind::Call { .. }
            | Kind::Prim(..)
            | Kind::Record(..)
            | Kind::Field(..)
            | Kind::Ctor { .. }
            | Kind::If(..)
            | Kind::Lam(..)
            | Kind::App(..)
            | Kind::Caller
            | Kind::Key(..)
            | Kind::KeyOf(..)
            | Kind::Tag(..)
            | Kind::Try(..)
            | Kind::Restrict(..)
            | Kind::EmptySet
            | Kind::Singleton(..)
            | Kind::Union(..)
            | Kind::For(..)
            | Kind::IsEmpty(..)
            | Kind::Exists(..)
            | Kind::Agg { .. }
            | Kind::Group { .. }
            | Kind::Top { .. }
            | Kind::Fix(..)
            | Kind::Fresh(..)
            | Kind::Placeholder { .. }
            | Kind::Only(..)
            | Kind::At { .. }
            | Kind::AtApart { .. }
            | Kind::Present { .. }
            | Kind::Reject(..)
            | Kind::Unreachable
            | Kind::Skip
            | Kind::Insert(..)
            | Kind::Delete(..)
            | Kind::Replace(..)
            | Kind::Rejects { .. }
            | Kind::Par(..)
            | Kind::Fail(..)
            | Kind::Block(..)
            | Kind::Transact(..) => {}
        }
    }
}

/// Returns the constructor indexes of relation `r`.
fn ctors(schema: &Schema, r: RelId) -> impl Iterator<Item = u32> {
    let n = schema.ty(schema.relation(r).elem_def).ctors().len();
    0..u32::try_from(n).expect("a sum has fewer than 2^32 constructors")
}

/// Returns whether a term of `kind` builds its value from operands whose own uses say how it is
/// used whole, so it uses nothing whole itself.
fn forwards(kind: &Kind) -> bool {
    match kind {
        Kind::Lam(..)
        | Kind::Singleton(..)
        | Kind::Restrict(..)
        | Kind::Only(..)
        | Kind::Try(..)
        | Kind::Transact(..)
        | Kind::If(..)
        | Kind::Case { .. }
        | Kind::Let(..)
        | Kind::LetBang(..)
        | Kind::Block(..)
        | Kind::At { .. }
        | Kind::AtApart { .. }
        | Kind::Fix(..)
        | Kind::For(..)
        | Kind::Union(..)
        | Kind::EmptySet
        | Kind::Record(..) => true,
        Kind::Var(..)
        | Kind::Const(..)
        | Kind::Prim(..)
        | Kind::Field(..)
        | Kind::Ctor { .. }
        | Kind::App(..)
        | Kind::Call { .. }
        | Kind::Caller
        | Kind::Key(..)
        | Kind::KeyOf(..)
        | Kind::Deref { .. }
        | Kind::Tag(..)
        | Kind::Rel(..)
        | Kind::Transition(..)
        | Kind::IsEmpty(..)
        | Kind::Exists(..)
        | Kind::Agg { .. }
        | Kind::Group { .. }
        | Kind::Top { .. }
        | Kind::Fresh(..)
        | Kind::Placeholder { .. }
        | Kind::Present { .. }
        | Kind::Reject(..)
        | Kind::Unreachable
        | Kind::Skip
        | Kind::Insert(..)
        | Kind::Delete(..)
        | Kind::Replace(..)
        | Kind::Upsert { .. }
        | Kind::Rejects { .. }
        | Kind::Par(..)
        | Kind::Fail(..) => false,
    }
}

/// Returns each field the access of field `name` of `base` reads, with where it reads it: in each
/// stored row `base` holds whose constructor declares it, or, with no such row, nowhere stored.
fn read_at(bodies: &mut Bodies, arena: &mut Arena, base: Tm, name: &str) -> Vec<(FieldRef, Seat)> {
    let schema = bodies.schema;
    let (base, fields) = stored_field(schema, arena.terms, base, name);
    if fields.is_empty() {
        return Vec::new();
    }
    let flow = arena.flows.flow(bodies, base);
    let mut out = Vec::new();
    for f in fields {
        let before = out.len();
        for &o in flow.origins() {
            if schema.relation(o.rel()).elem_def == f.def()
                && f.ctor().is_none_or(|c| c == o.ctor())
            {
                out.push((f, Seat::Row(o.rel(), o.ctor())));
            }
        }
        if flow.is_unknown() {
            out.push((f, Seat::Unknown));
        }
        if out.len() == before {
            out.push((f, Seat::Unstored));
        }
    }
    out
}

/// Returns the fields of a stored row that the access of field `name` of `base` reads, with the
/// term whose value holds them: the field of `base`'s type, in each constructor its type admits,
/// or, when `base` builds a value, the field its argument for `name` copies through `with`.
/// Returns none for an argument the expression builds itself, whose reads are its own terms'.
fn stored_field(schema: &Schema, terms: &Terms, mut base: Tm, name: &str) -> (Tm, Vec<FieldRef>) {
    let mut name = name.to_owned();
    while let Kind::Ctor { fields, .. } | Kind::Record(fields) = terms.kind(base) {
        let Some(&(_, arg)) = fields.iter().find(|(f, _)| *f == name) else {
            break;
        };
        if let Kind::Field(row, copied) = terms.kind(arg)
            && terms.is_transport(arg)
        {
            (base, name) = (*row, copied.clone());
        } else if copies(terms, arg) {
            break;
        } else {
            return (base, Vec::new());
        }
    }
    let Ty::Data { def, ctors, .. } = terms.ty(base) else {
        return (base, Vec::new());
    };
    let named: Vec<FieldRef> = schema
        .ty(*def)
        .field_refs()
        .filter(|(_, d)| d.name == name)
        .map(|(f, _)| f)
        .collect();
    assert!(
        !named.is_empty(),
        "a checked field access names a field of its base's type: `{name}`"
    );
    let admitted: Vec<FieldRef> = named
        .iter()
        .copied()
        .filter(|f| {
            f.ctor()
                .is_none_or(|c| ctors.as_ref().is_none_or(|cs| cs.contains(&c)))
        })
        .collect();
    (base, if admitted.is_empty() { named } else { admitted })
}

/// Returns the fields of stored rows whose value `t` is or is read through, with where each is
/// read: those of a field access and of its base, those of the key a dereference follows, or
/// those a variable of the aliases of `arena` holds.
fn held_fields(bodies: &mut Bodies, arena: &mut Arena, t: Tm) -> BTreeSet<(FieldRef, Seat)> {
    let terms = arena.terms;
    if let Kind::Var(v) = terms.kind(t) {
        return arena.aliases.get(v).cloned().unwrap_or_default();
    }
    if let Kind::Deref { key, .. } = terms.kind(t) {
        return held_fields(bodies, arena, *key);
    }
    if let Kind::Field(x, name) = terms.kind(t)
        && !terms.is_transport(t)
    {
        let mut out = held_fields(bodies, arena, *x);
        out.extend(read_at(bodies, arena, *x, name));
        return out;
    }
    BTreeSet::new()
}

/// Returns whether `t` holds a field `with` copies.
fn copies(terms: &Terms, t: Tm) -> bool {
    terms.search(t, |s| {
        if terms.is_transport(s) {
            Search::Found
        } else {
            Search::Into(terms.children(s))
        }
    })
}

/// Returns the relation of the upsert `t` when its conflict branch can leave the stored row in its
/// result.
fn keeping_upsert(terms: &Terms, t: Tm) -> Option<RelId> {
    match terms.kind(t) {
        Kind::Rejects { insert, .. } => keeping_upsert(terms, *insert),
        Kind::Upsert {
            rel,
            old,
            otherwise,
            ..
        } => (!terms.replaces(*otherwise, *old)).then_some(*rel),
        Kind::Var(..)
        | Kind::Const(..)
        | Kind::Prim(..)
        | Kind::Record(..)
        | Kind::Field(..)
        | Kind::Ctor { .. }
        | Kind::Case { .. }
        | Kind::If(..)
        | Kind::Let(..)
        | Kind::Lam(..)
        | Kind::App(..)
        | Kind::Call { .. }
        | Kind::Caller
        | Kind::Key(..)
        | Kind::KeyOf(..)
        | Kind::Deref { .. }
        | Kind::Tag(..)
        | Kind::Try(..)
        | Kind::Rel(..)
        | Kind::Transition(..)
        | Kind::Restrict(..)
        | Kind::EmptySet
        | Kind::Singleton(..)
        | Kind::Union(..)
        | Kind::For(..)
        | Kind::IsEmpty(..)
        | Kind::Exists(..)
        | Kind::Agg { .. }
        | Kind::Group { .. }
        | Kind::Top { .. }
        | Kind::Fix(..)
        | Kind::Fresh(..)
        | Kind::Placeholder { .. }
        | Kind::Only(..)
        | Kind::At { .. }
        | Kind::AtApart { .. }
        | Kind::Present { .. }
        | Kind::Reject(..)
        | Kind::Unreachable
        | Kind::Skip
        | Kind::Insert(..)
        | Kind::Delete(..)
        | Kind::Replace(..)
        | Kind::Par(..)
        | Kind::Fail(..)
        | Kind::LetBang(..)
        | Kind::Block(..)
        | Kind::Transact(..) => None,
    }
}

/// Returns whether `t` names `row` anywhere.
fn names_row(terms: &Terms, t: Tm, row: Var) -> bool {
    terms.search(t, |s| {
        if terms.kind(s).as_var() == Some(row) {
            Search::Found
        } else {
            Search::Into(terms.children(s))
        }
    })
}

/// Returns the relation `rel` names in `schema`: a relation a later operator adds once it is
/// declared under its name, else `None`.
fn declared(schema: &Schema, rel: RelRef) -> Option<RelId> {
    match rel {
        RelRef::Declared(id) => Some(id),
        RelRef::Ahead(a) => {
            let (module, name) = schema.ahead_relation(a);
            let at = schema
                .relations
                .iter()
                .position(|r| r.module == module && r.name == name)?;
            Some(RelId(u32::try_from(at).expect("fewer than 2^32 relations")))
        }
    }
}

/// Returns whether `e` is a variable or a stored field's access through field accesses and
/// dereferences of a variable, whose fields a variable bound to it uses at each of its
/// occurrences.
fn binds_alias(terms: &Terms, e: Tm) -> bool {
    if let Kind::Deref { key, .. } = terms.kind(e) {
        return binds_alias(terms, *key);
    }
    if let Kind::Field(x, _) = terms.kind(e) {
        return !terms.is_transport(e) && binds_alias(terms, *x);
    }
    terms.kind(e).as_var().is_some()
}

/// Returns each child of `t` with whether its value is used whole, given whether the value of `t`
/// is, and how it is used, given how the value of `t` is. A merge, of the operands of a union or of
/// what the body of a `for` yields other than the values its generators bind, compares values
/// whole, or only by key when they are rows of one relation as stored in one state; a union or
/// `for` whose result is used whole uses what it merges whole. A count, sum or average takes a
/// value for each binding of its source, duplicates kept, and compares none.
/// The children of a `for` are the sources and the innermost body of the chain of `for`s each the
/// body of the one before. A field of a constructor or record a term builds is used whole as the
/// term is. Any other child whose value becomes part of the value of `t` is used as `t` is; one
/// only read in part, bound to a variable whose occurrences are judged, ranged over, tested for
/// emptiness or written is not; any other is. The condition of an `if`, the scrutinee of a
/// `match` and each operand of an equality with a constant decide, except within a field of a
/// constructor or record a term builds whose value decides nothing, where the choice is of that
/// field's value and they are used as values. A branch of an `if` on a constructor built in
/// place, or an arm of a `match` on one, that evaluation does not take is unused. The value a
/// `let` binds and each argument of a call are evaluated, not whole; their other uses are those
/// of the variable's occurrences and of the body's parameter. Any other child is used as `t` is.
///
/// Preconditions: `o` is used.
fn operands(bodies: &mut Bodies, arena: &mut Arena, o: Occurrence) -> Vec<Occurrence> {
    let Occurrence {
        t,
        whole,
        used,
        built,
    } = o;
    let terms = arena.terms;
    let kind = terms.kind(t);
    let built = !matches!(used, Use::Decides { .. }) && (built || kind.built_fields().is_some());
    let decides = |distinguishes| {
        if built {
            Use::Value
        } else {
            Use::Decides { distinguishes }
        }
    };
    let tests = decides(true);
    let all = |whole: Whole| {
        kind.children()
            .into_iter()
            .map(|c| (c, whole, used))
            .collect()
    };
    let with = |cs: Vec<(Tm, Whole)>| cs.into_iter().map(|(c, w)| (c, w, used)).collect();
    let children: Vec<(Tm, Whole, Use)> = match kind {
        Kind::Field(..)
        | Kind::Key(..)
        | Kind::KeyOf(..)
        | Kind::Tag(..)
        | Kind::Deref { .. }
        | Kind::IsEmpty(..)
        | Kind::Exists(..)
        | Kind::Insert(..)
        | Kind::Delete(..)
        | Kind::Replace(..)
        | Kind::Rejects { .. } => all(Whole::No),
        Kind::Singleton(..)
        | Kind::Restrict(..)
        | Kind::Only(..)
        | Kind::Try(..)
        | Kind::Lam(..)
        | Kind::Transact(..)
        | Kind::Record(..)
        | Kind::Ctor { .. } => all(whole),
        Kind::If(c, a, b) => vec![
            (*c, Whole::Yes, tests),
            (*a, whole, taken(terms, *c, ctor::TRUE, used)),
            (*b, whole, taken(terms, *c, ctor::FALSE, used)),
        ],
        Kind::Call { args, .. } => args
            .iter()
            .map(|&a| (a, Whole::No, Use::Evaluated))
            .collect(),
        Kind::Prim(Prim::Eq, xs) if xs.iter().any(|&x| terms.kind(x).as_const().is_some()) => {
            xs.iter().map(|&x| (x, Whole::Yes, tests)).collect()
        }
        Kind::Let(_, e, body) => vec![(*e, Whole::No, Use::Evaluated), (*body, whole, used)],
        Kind::For(..) => with(chain(bodies, arena, t, whole)),
        Kind::Union(a, b) => {
            let w = merging(bodies, arena, t, whole);
            with(vec![(*a, w), (*b, w)])
        }
        Kind::LetBang(_, e, body) => with(vec![(*e, Whole::No), (*body, whole)]),
        Kind::Block(w, body) => with(vec![(*w, Whole::Yes), (*body, whole)]),
        Kind::At { point, .. } if !bodies.past => with(vec![(*point, Whole::Yes)]),
        Kind::At { point, body, .. } => with(vec![(*point, Whole::Yes), (*body, whole)]),
        Kind::AtApart { point, args, .. } => with(
            std::iter::once(point)
                .chain(args)
                .map(|x| (*x, Whole::Yes))
                .collect(),
        ),
        Kind::Case { scrutinee, arms } => {
            let matched = decides(arms.iter().any(|a| a.body != arms[0].body));
            let w = if arms_bind_rows(terms, *scrutinee, arms) {
                Whole::No
            } else {
                Whole::Yes
            };
            let mut out = vec![(*scrutinee, w, matched)];
            out.extend(arms.iter().map(
                |&CaseArm {
                     ctor: c, body: b, ..
                 }| (b, whole, taken(terms, *scrutinee, c, used)),
            ));
            out
        }
        Kind::Fix(binds, body) => {
            let mut out: Vec<(Tm, Whole)> = binds.iter().map(|&(_, e)| (e, Whole::No)).collect();
            out.push((*body, whole));
            with(out)
        }
        Kind::Agg {
            op: Agg::Count | Agg::Sum | Agg::Avg,
            source,
            body,
            ..
        } => with(vec![(*source, Whole::No), (*body, Whole::No)]),
        Kind::Agg { source, body, .. } => with(vec![(*source, Whole::No), (*body, Whole::Yes)]),
        Kind::Group { source, by, .. } => with(vec![(*source, Whole::No), (*by, Whole::Yes)]),
        Kind::Top {
            count,
            keys,
            source,
            ..
        } => {
            let mut out = vec![(*count, Whole::Yes), (*source, Whole::No)];
            out.extend(keys.iter().map(|&(k, _)| (k, Whole::Yes)));
            with(out)
        }
        Kind::Present {
            source,
            keys,
            take,
            after,
            ..
        } => {
            let mut out = vec![(*source, Whole::No)];
            out.extend(keys.iter().map(|&(k, _)| (k, Whole::Yes)));
            out.extend(take.iter().chain(after).map(|&c| (c, Whole::Yes)));
            with(out)
        }
        Kind::Upsert {
            rows, otherwise, ..
        } => with(vec![(*rows, Whole::No), (*otherwise, Whole::Yes)]),
        Kind::Var(..)
        | Kind::Const(..)
        | Kind::Prim(..)
        | Kind::App(..)
        | Kind::Caller
        | Kind::Rel(..)
        | Kind::Transition(..)
        | Kind::EmptySet
        | Kind::Fresh(..)
        | Kind::Placeholder { .. }
        | Kind::Reject(..)
        | Kind::Unreachable
        | Kind::Skip
        | Kind::Par(..)
        | Kind::Fail(..) => all(Whole::Yes),
    };
    children
        .into_iter()
        .map(|(t, whole, used)| Occurrence {
            t,
            whole,
            used,
            built,
        })
        .collect()
}

/// Returns how a merge uses the values it merges, those of `of`: whole when its result is used
/// whole or they are other than rows of one relation as stored in one state, else by key.
fn merging(bodies: &mut Bodies, arena: &mut Arena, of: Tm, whole: Whole) -> Whole {
    if whole == Whole::Yes || !arena.flows.flow(bodies, of).keyed() {
        Whole::Yes
    } else {
        Whole::Key
    }
}

/// Returns the sources and the innermost body of the chain of `for`s from `t`, each the body of
/// the one before, with whether each is used whole: the body as `t` is when it yields only values
/// the chain's generators bind, else as a merge of what it yields.
fn chain(bodies: &mut Bodies, arena: &mut Arena, t: Tm, whole: Whole) -> Vec<(Tm, Whole)> {
    let terms = arena.terms;
    let (mut vars, mut out, mut body) = (Vec::new(), Vec::new(), t);
    while let Kind::For(y, e, b) = terms.kind(body) {
        vars.push(*y);
        out.push((*e, Whole::No));
        body = *b;
    }
    let yields = if yields_only(terms, body, &vars) {
        whole
    } else {
        merging(bodies, arena, body, whole)
    };
    out.push((body, yields));
    out
}

/// Returns whether the branch of constructor `ctor` of a choice on `t` is never taken: `t` builds
/// a value of another constructor in place.
fn dead(terms: &Terms, t: Tm, ctor: u32) -> bool {
    terms
        .kind(t)
        .as_ctor()
        .is_some_and(|(built, _)| built != ctor)
}

/// Returns how the branch of constructor `ctor` of a choice on `t` is used: as `used`, unused
/// when it is never taken.
fn taken(terms: &Terms, t: Tm, ctor: u32, used: Use) -> Use {
    if dead(terms, t, ctor) {
        Use::Unused
    } else {
        used
    }
}

/// Add to `renames` each variable `t` binds to the value of another variable, with that variable:
/// a `let` of a variable, and the variable of each arm of a `match` on one.
fn renamed(terms: &Terms, t: Tm, renames: &mut BTreeMap<Var, Var>) {
    let var = |e: Tm| {
        if let Kind::Var(w) = terms.kind(e) {
            Some(*w)
        } else {
            None
        }
    };
    if let Kind::Let(v, e, _) = terms.kind(t)
        && let Some(w) = var(*e)
    {
        renames.insert(*v, w);
    }
    if let Kind::Case { scrutinee, arms } = terms.kind(t)
        && let Some(w) = var(*scrutinee)
    {
        for &CaseArm { var: v, .. } in arms {
            renames.insert(v, w);
        }
    }
}

/// Returns the variables of the abstractions `t` is a chain of, outermost first.
fn parameters(terms: &Terms, mut t: Tm) -> Vec<Var> {
    let mut out = Vec::new();
    while let Kind::Lam(x, body) = terms.kind(t) {
        out.push(*x);
        t = *body;
    }
    out
}

/// Returns whether every element the set `t` yields is the value of one of `xs`.
fn yields_only(terms: &Terms, t: Tm, xs: &[Var]) -> bool {
    match terms.kind(t) {
        Kind::Singleton(e) => terms.kind(*e).as_var().is_some_and(|v| xs.contains(&v)),
        Kind::EmptySet => true,
        Kind::Union(a, b) | Kind::If(_, a, b) => {
            yields_only(terms, *a, xs) && yields_only(terms, *b, xs)
        }
        Kind::Case { arms, .. } => arms.iter().all(|a| yields_only(terms, a.body, xs)),
        Kind::Let(_, _, b) | Kind::Restrict(b, _) => yields_only(terms, *b, xs),
        Kind::Var(..)
        | Kind::Const(..)
        | Kind::Prim(..)
        | Kind::Record(..)
        | Kind::Field(..)
        | Kind::Ctor { .. }
        | Kind::Lam(..)
        | Kind::App(..)
        | Kind::Call { .. }
        | Kind::Caller
        | Kind::Key(..)
        | Kind::KeyOf(..)
        | Kind::Deref { .. }
        | Kind::Tag(..)
        | Kind::Try(..)
        | Kind::Rel(..)
        | Kind::Transition(..)
        | Kind::For(..)
        | Kind::IsEmpty(..)
        | Kind::Exists(..)
        | Kind::Agg { .. }
        | Kind::Group { .. }
        | Kind::Top { .. }
        | Kind::Fix(..)
        | Kind::Fresh(..)
        | Kind::Placeholder { .. }
        | Kind::Only(..)
        | Kind::At { .. }
        | Kind::AtApart { .. }
        | Kind::Present { .. }
        | Kind::Reject(..)
        | Kind::Unreachable
        | Kind::Skip
        | Kind::Insert(..)
        | Kind::Delete(..)
        | Kind::Replace(..)
        | Kind::Upsert { .. }
        | Kind::Rejects { .. }
        | Kind::Par(..)
        | Kind::Fail(..)
        | Kind::LetBang(..)
        | Kind::Block(..)
        | Kind::Transact(..) => false,
    }
}

/// Returns whether every arm of a `match` on `scrutinee` binds a row of the scrutinee's type, so
/// the arms' uses of their variables are what reads it.
fn arms_bind_rows(terms: &Terms, scrutinee: Tm, arms: &[CaseArm<Tm>]) -> bool {
    let Ty::Data { def, .. } = terms.ty(scrutinee) else {
        return true;
    };
    arms.iter()
        .all(|a| matches!(&terms.var_info(a.var).ty, Ty::Data { def: d, .. } if d == def))
}

/// Add every declared type a value of `ty` holds at any depth, through no reference.
fn rows_in(ty: &Ty, out: &mut BTreeSet<TypeId>) {
    if let Ty::Data { def, .. } = ty {
        out.insert(*def);
    }
    ty.children().into_iter().for_each(|t| rows_in(t, out));
}
